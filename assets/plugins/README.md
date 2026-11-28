# 插件目录（展示层事实，不是运行环境）

`assets/plugins/<pack>/` 是 `GET /api/v1/marketplace` 的数据源，也是插件市场的
**展示层事实**：每个包的名字、描述、作者、许可证、关键词、仓库和声明的 MCP
server 都来自这里的 `plugin.json`。

**目录本身不安装、不运行任何东西。** 真正把插件跑起来需要：

1. 一份能启动 stdio MCP server 的 sidecar / 沙箱（本仓控制面只拨 http/sse，
   不 spawn 进程，见 `docs/design/mcp-connectors.md`）；
2. Python / Node 依赖与 key（见 `assets/mcp/<pack>.json` 的 `requires` 和
   `assets/mcp/servers/<pack>/README.md`）；
3. 安装流程（v1 的 `POST /api/v1/plugins` 对 `source_url` 明确回 501
   `source_url_unsupported`，所以目录里的 Install 按钮当前只负责展示）。

## 目录约定

```text
assets/plugins/
  README.md                 ← 本文件
  <pack>/plugin.json       ← 从 dsalpha plugins/<pack>/plugin.json 逐字节拷贝
  <pack>/README.md         ← 从 dsalpha plugins/<pack>/README.md 拷贝；上游没有则留空占位
```

- **`plugin.json` 是唯一事实**：`crates/roostbot-api/src/plugin_catalog.rs` 用
  `include_str!` 把它编进二进制，字段原样解析，不复制第二份元数据；
- 新增一个包 = 拷贝目录 + 在 `plugin_catalog.rs` 的 `PACK_SOURCES` 里加一行；
  `catalog_covers_every_directory` 测试会断言嵌入的包与磁盘上的目录一致，
  漏接会红；
- `README.md` 在 `a-share` / `alternative_data` / `sec-filings` / `trading-desk`
  四个包里逐字节拷贝自 dsalpha；另外五个包（`langalpha_deliverables` /
  `langalpha_market_data` / `langalpha_research` / `langalpha_service` /
  `yfinance`）在 dsalpha 里**没有** `README.md`，这里留空文件占位，让每个包目录
  同形——不编造内容。

## `plugin.json` → `MarketplaceEntry` 的字段对应

前端类型见 `apps/web/src/pages/ChatAgent/utils/api/marketplace.ts` 的
`MarketplaceResponse` / `MarketplaceEntry`（本仓前端只认这个形状）。

| `plugin.json` | `MarketplaceEntry` | 说明 |
|---|---|---|
| `name` | `name` | 规范名（带连字符，如 `alternative-data`） |
| `description` | `description` | 原样 |
| `license` | `license` | 原样 |
| `author.name` / `author.url` | `publisher.name` / `publisher.url` | `publisher.official` 恒 true（目录由本产品发布） |
| `homepage` | `homepage` | 原样 |
| `keywords` | `keywords` | 原样 |
| `extensions.ai.langalpha.servers` | `contents.connectors` | 只取 server 名，不复制 schema |
| `extensions.ai.langalpha.servers.*.vault_blueprints` | `contents.keys` | 只取 name/label |
| — | `contents.skills` | **不猜**：技能资产在另一条迁移线，目录里没有技能文件时留空数组 |
| — | `category` | 下面这张表；`plugin.json` 没有分类字段 |
| — | `icon_url` | **恒 null**：`plugin.json` 里的 icon 是厂商域名/外站 URL，而前端 `bundleArt()` 只接受本站路径；交给前端画 fallback mark |
| — | `source_url` | `https://github.com/roost-infra/dsalpha/tree/main/plugins/<pack>`（来源出处，不是可安装的 v1 源） |
| — | `installed` / `plugin` / `update_available` | 目录是静态的，恒 `false` / `null` / `false` |
| — | `coverage` | `null`：`plugin.json` 不声明资产类别覆盖 |
| — | `requires` | 见 `assets/mcp/<pack>.json` 的 `requires`，人话摘要 |

分类映射（`plugin_catalog.rs` 里的 `category_of`；未列出的 → `null` → 前端
归到 `other`）：

| pack | category |
|---|---|
| `a-share` / `alternative_data` / `langalpha_market_data` / `sec-filings` / `yfinance` | `data` |
| `langalpha_research` | `research` |
| `langalpha_deliverables` | `reporting` |
| `trading-desk` | `trading` |
| `langalpha_service` | `null`（平台/自动化，不对应前端 chip） |

## 响应里的 `source`

`GET /api/v1/marketplace` 在 `MarketplaceResponse` 之外多回一个
`"source": "bundled"`：它是"这些条目编进了二进制，不是运维放的
`marketplace.json`"的标记。旧响应的 `{"plugins": [], "source": "static"}` 形状
已经废弃（前端从来读的是 `entries`，不是 `plugins`）。

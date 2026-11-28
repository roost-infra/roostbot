# Bot 市场内置目录

`catalog.json` 是**编进二进制**的 Bot 模板目录（`include_str!`，见
`crates/roostbot-api/src/bot_market.rs`）。加模板 = 改这个文件 + 一次提交；
同一个 build 的所有部署提供同一份目录，市场不依赖任何上游服务。

来源：dsalpha `src/server/services/bot_market/catalog.json`
（`catalog_version` 1.1.0，71 个模板 / 6 个分类，逐字节拷贝）。

模板字段：

- `slug` / `name` / `summary` / `description` / `category` / `tags` /
  `icon` / `featured` / `version`；
- `template.persona` / `model` / `skills` / `tools_allow` / `tools_deny` /
  `approval` / `memory_scopes`——安装时**复制**成用户工作区里的新 Bot，
  之后目录再改也不会回写已安装的副本。

校验在加载时完成：slug 唯一、`category` 必须在 `categories` 里、
`template.persona` 非空（见 `Catalog::load`）。

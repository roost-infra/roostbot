# quant-mcp

JingxuanC 的量化 MCP 伞包。它把 11 个独立仓库的 MCP 服务收进同一个 Roostbot
插件目录，按需启用：

- **HTTP 服务**（astock / global / news / causal / causal-chain / factor-miner / kronos）
  先按各自仓库启动，再通过 `ROOSTBOT_*_MCP_URL` 指向它们；没有 URL 的服务不会注册。
- **stdio 服务**（chanlun / wechat / causal-memory / anchor）由沙箱 sidecar 启动，
  需要镜像里有对应二进制；`ROOSTBOT_MCP_SIDECAR_PACKS=quant-mcp` 选中本包。

每个 server 的仓库、依赖与工具数见 `assets/mcp/quant-mcp.json` 的 `requires` 与各仓库 README。
这个包只做**接入与展示**，不下载模型、不初始化 qlib、不代替用户配置 license。

# 迁移过来的 stdio MCP server（参考资产，不能直接跑）

这里是从 dsalpha `plugins/<pack>/` 拷过来的 Python stdio server **入口文件**，
与 `assets/mcp/<pack>.json` 里的预设一一对应。

**它们不是自包含的。** 每个文件都从 dsalpha 的仓库根 import 共享包：

- `mcp_servers.*`（`_schemas` / `_envelope` / `_bootstrap` / `_dates` / …）
- `data_client.*`、`market_protocol`、`_browser` / `_extract` 等

所以单独 `python assets/mcp/servers/yfinance/yf_price_mcp_server.py` 会
`ModuleNotFoundError`。要真正运行，sidecar 需要同时提供：

1. 这些共享包（dsalpha 仓库根的 `mcp_servers/`、`data_client/`、`market_protocol/`）；
2. 各包自己的第三方依赖与 key（见每个子目录的 `README.md`）；
3. 一个能 spawn stdio 进程的沙箱。本仓控制面只注册 http/sse 预设，不 spawn。

## 为什么不把预设直接接进工具面

`assets/mcp/<pack>.json` 全部 `"enabled": false`：本仓没有这些 Python/Node 依赖，
也没有 key（`FMP_API_KEY` / `GINLIX_DATA_URL` / `X_BEARER_TOKEN` / `yfinance`）。
`GET /api/v1/mcp/presets` 会列出它们并带 `disabled_reason`；禁用的预设**不进工具面**。
README 写清启动命令，是为了让后续接入 sidecar 时不用回头翻 dsalpha，而不是声称
现在就能跑。

## 布局

```text
assets/mcp/servers/
  README.md
  alternative_data/          x_mcp_server.py, scrape_mcp_server.py
  langalpha_market_data/     price_data / fundamentals / macro / options
  yfinance/                  yf_price / yf_market / yf_fundamentals / yf_analysis
```

`_bootstrap.py` 是 dsalpha 的路径垫片（把仓库根插进 `sys.path`），跟着入口文件
一起拷贝，保留原样。

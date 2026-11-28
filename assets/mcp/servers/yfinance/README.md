# yfinance servers

Four stdio entrypoints over Yahoo Finance.

| server | file | deps |
|---|---|---|
| `yf_price` | `yf_price_mcp_server.py` | `yfinance`, `pandas`, `mcp`, dsalpha `data_client.normalize`, `market_protocol`, `mcp_servers._envelope` / `_schemas` / `_yf_common` |
| `yf_market` | `yf_market_mcp_server.py` | `yfinance`, `pandas`, `mcp`, `mcp_servers._envelope` / `_schemas` / `_yf_common` |
| `yf_fundamentals` | `yf_fundamentals_mcp_server.py` | `yfinance`, `pandas`, `mcp`, `mcp_servers._envelope` / `_schemas` / `_yf_common` |
| `yf_analysis` | `yf_analysis_mcp_server.py` | `yfinance`, `mcp`, `mcp_servers._envelope` / `_schemas` / `_yf_common` |

No key: Yahoo Finance is public (it rate-limits by IP). The docstrings in these
files are the agent prompt surface and are content-pinned upstream; do not edit
them in this repo.

## Launch (sidecar, after installing the deps)

```bash
export PYTHONPATH=/path/to/dsalpha:$PYTHONPATH
uv run python assets/mcp/servers/yfinance/yf_price_mcp_server.py
# yf_market_mcp_server.py / yf_fundamentals_mcp_server.py / yf_analysis_mcp_server.py
```

`uv` and the `yfinance`/`pandas` packages are not installed by this repo, so the
preset is disabled and only listed by `GET /api/v1/mcp/presets`.

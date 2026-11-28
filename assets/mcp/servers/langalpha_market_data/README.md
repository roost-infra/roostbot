# langalpha_market_data servers

Four stdio entrypoints backed by dsalpha's `data_client` and FMP.

| server | file | deps |
|---|---|---|
| `price_data` | `price_data_mcp_server.py` | `pandas`, `mcp`, dsalpha `data_client`, `mcp_servers._envelope` / `_schemas` |
| `fundamentals` | `fundamentals_mcp_server.py` | `pandas`, `mcp`, dsalpha `data_client`, `mcp_servers._envelope` / `_schemas` |
| `macro` | `macro_mcp_server.py` | `mcp`, dsalpha `data_client.fmp`, `mcp_servers._dates` / `_envelope` / `_schemas` |
| `options` | `options_mcp_server.py` | `pandas`, `mcp`, dsalpha `data_client` / `market_protocol`, `mcp_servers.*` |

Keys: `FMP_API_KEY` for price/fundamentals/macro, `GINLIX_DATA_URL` for
price/fundamentals/options. `assets/mcp/langalpha_market_data.json` keeps the same
placeholder env map.

## Launch (sidecar, after installing the deps)

```bash
export PYTHONPATH=/path/to/dsalpha:$PYTHONPATH
export FMP_API_KEY=... GINLIX_DATA_URL=...
uv run python assets/mcp/servers/langalpha_market_data/price_data_mcp_server.py
# fundamentals_mcp_server.py / macro_mcp_server.py / options_mcp_server.py
```

None of these packages or keys ship with this repo, so the preset is disabled and
the endpoint is only listed by `GET /api/v1/mcp/presets`.

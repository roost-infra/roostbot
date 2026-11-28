# alternative_data servers

Two stdio entrypoints. Neither runs without the shared packages from the dsalpha
repository root (this repo does not vendor them).

| server | file | deps beyond the Python stdlib |
|---|---|---|
| `x_api` | `x_mcp_server.py` | `mcp` SDK, `httpx`, dsalpha `mcp_servers._schemas`, `X_BEARER_TOKEN` (per call, from the vault) |
| `scrape` | `scrape_mcp_server.py` | `mcp` SDK, `scrapling`, dsalpha `mcp_servers._browser` / `_extract` / `_schemas` |

## Launch (sidecar, after installing the deps)

```bash
export PYTHONPATH=/path/to/dsalpha:$PYTHONPATH   # provides mcp_servers.*
uv run python assets/mcp/servers/alternative_data/x_mcp_server.py
uv run python assets/mcp/servers/alternative_data/scrape_mcp_server.py
```

`x_api` ships with an empty `env` on purpose: the bearer token reaches the tool as
a per-call argument read from the vault, not from the subprocess environment.
`scrape` imports `scrapling` as a library instead of running `scrapling mcp`,
because the package entrypoint is pinned to the `mcp` 1.x SDK era.

`assets/mcp/alternative_data.json` keeps both servers under one disabled preset.

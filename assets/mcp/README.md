# 沙箱内 MCP 客户端（T2）

`mcp_client.py` 是 roostbot 在 **沙箱里**执行 MCP 工具调用的唯一实现。没有它，
`binding=ptc` 的工具只有 wrapper、没有进程/连接，`execute_code` 里 `import` 得到
的是“看起来能用、调用必失败”的模块——这正是 dsalpha 差距表里“最大缺口”之一。

产物：

| 文件 | 用途 |
|---|---|
| `mcp_client.py` | 单文件客户端，**只用标准库**（subprocess/json/urllib/threading） |
| `demo_server.py` | 测试用 stdio MCP server，暴露 `echo` 与 `big` |
| `tests/test_mcp_client.py` | 19 条 `unittest`（stdio / http / 超时 / 落盘 / 折叠 / 验收命令） |

## 1. 布局与 wrapper 契约

按 Lead 裁定，采用 **dsalpha 同形**：`<ws>/.agents/tools/` 这个目录本身就是
Python 包 `tools`，`sys.path` 只加 `<ws>/.agents`。

```text
<ws>/.agents/                     # sys.path 加这一层
    tools/                        # Python 包 tools（不是 tools/tools）
        __init__.py               # 必须保持空（不做隐式 import）
        mcp_client.py             # 本客户端（T3 拷贝进来）
        mcp_client_config.json    # 本工作区启用的 server 集合（唯一配置来源）
        demo.py                   # wrapper（T3 生成）
        demo/docs/                # 工具文档（agent 可读）
```

wrapper 由 T3 生成，**包内相对导入**：

```python
from tools.mcp_client import call_tool

def echo(text):
    return call_tool("demo", "echo", {"text": text})
```

> **与 dsalpha 的差异**：dsalpha 的 wrapper 写 `from mcp_client import ...`，因为它
> 额外把 `_internal/src` 放进了 `sys.path`。我们不复刻那层路径，所以 wrapper 必须
> 用 `tools.mcp_client`；不要照 dsalpha 改回顶层 import。

agent 侧：

```python
from tools.demo import echo
print(echo("hi"))          # -> hi
```

## 2. 配置来源

`<ws>/.agents/tools/mcp_client_config.json`（`ROOSTBOT_MCP_CONFIG` 可显式覆盖）：

```json
{
  "servers": {
    "demo": {
      "transport": "stdio",
      "command": "python3",
      "args": ["/abs/path/demo_server.py"],
      "env": {"DEMO_KEY": "${vault:DEMO_KEY}"},
      "enabled": true
    },
    "remote": {
      "transport": "http",
      "url": "https://vendor.example/mcp",
      "headers": {"Authorization": "Bearer ${vault:VENDOR_TOKEN}"},
      "enabled": true
    }
  }
}
```

- 支持的键：`transport`（`stdio`/`http`）、`command`、`args`、`env`、`env_keys`、
  `url`、`headers`、`cwd`、`enabled`、`untrusted`（缺省 **true**）、`timeout`（可选，
  覆盖单次 120s）。
- **调用时校验**：每次 `call_tool` 都重新读配置（按 mtime/size 缓存）。server 不在
  配置里、`enabled=false`、或被 `ROOSTBOT_ALLOWED_MCP_SERVERS` 收窄 →
  `MCPToolDisabled`，**不静默放行**。
- 配置定位主路径是 `tools.__path__[0]/mcp_client_config.json`，另有 cwd 向上找
  `.agents/tools/` 的兜底。

## 3. 密钥注入（唯一方式：受限文件）

`${vault:NAME}` 只从 **本 run 的受限文件**解析：

```text
<ws>/.roostbot/mcp_vault_secrets.json     # 权限 600，宿主每 run 重写/run 结束删除
```

- 路径可用 `ROOSTBOT_MCP_VAULT_FILE` 覆盖；**不回退 `os.environ`**（这是安全边界，
  与 dsalpha 一致）。
- 缺密钥时错误里只出现 **NAME**，绝不出现值。
- 客户端读文件时若权限不是 600 会在 stderr 告警（不失败，宿主 umask 可能不同）。
- 解析时机：stdio 在 **spawn 子进程时**进 env/args；http 在 **每次请求时**进 URL/headers。
  不可信 server 只继承 `PATH/HOME/LANG/LC_ALL/TMPDIR/TZ`，不继承控制面环境。
- 安全模型：文件只在沙箱工作区内、只在本 run 有效；明文值只存在于沙箱进程内存与
  子进程环境，不进模型上下文、不进产物清单（`.roostbot/` 不算产物）。

## 4. 上限与超时

| 约束 | 值 | 行为 |
|---|---|---|
| 单次返回值 | 256 KiB | 更大 → 写 `<ws>/.roostbot/mcp-results/`（目录 700、文件 600），只回 `{"path","bytes","truncated":true}` |
| 单次调用 | 120s（config 可覆盖） | `MCPTimeoutError`；**杀掉子进程**，下一次调用重开干净进程 |
| stdio 启动/initialize | 30s | `MCPTimeoutError` |
| 单条回复读取 | 16 MiB | 超限杀进程，避免 OOM |
| stdio 进程复用 | 每解释器每 server 一个 | 同一个 `execute_code` 内复用，进程退出即收掉 |

## 5. 工具名折叠

与 dsalpha `services/egress` 的实现一致（T1 的 Rust 版读同一份
`assets/mcp/fold_vectors.json` 做跨语言对照）：

```python
unicodedata.normalize("NFKC", name).strip().casefold()
```

**不删除分隔符**：`get_stock_data` 与 `get-stock-data` 是两个工具，不能误合并；
全角 `ｇｅｔ` 与 `GET` 折叠后都是 `get`；首尾空白被 strip。

折叠**只用于比较名字，绝不用于构造拒绝清单或改写转发内容**——vendor 收到的仍是
调用方写的原始字节。客户端里只用在 `list_tools` 的 `folded` 字段、折叠重名检测、
`resolve_tool_name`；`tools/list` 里两个工具折叠后同名会报错，避免快照/绑定/relay
各自以为在说同一个工具。

## 6. 测试与验收

```bash
python3 -m unittest discover assets/mcp/tests -v     # 19 条
cargo test -p roostbot-tools --test mcp_client_python # Rust 侧一条集成测试
```

端到端（真实工作区目录，wrapper 由 T3 生成后）：

```bash
python3 -c "import sys; sys.path.insert(0,'/tmp/ws/.agents'); from tools.demo import echo; print(echo('hi'))"
# 期望输出: hi
```

测试里 `OverlayAcceptanceTests` 就是按这个命令、这个 overlay 形态跑 subprocess，
确保不是“单元测试绿、import 不通”。

## 7. 与 dsalpha 的差异（本批次不做）

| dsalpha | 我们 | 原因 |
|---|---|---|
| supervisor 守护进程（跨 execute_code 复用进程） | 不做，每解释器按 server 复用 | 先让调用通；PTC 每次执行本来就是新进程 |
| provenance trace（`MCP_TRACE_FILE`） | 不做 | 可后置；结果指纹/截断是下一层 |
| egress relay / OAuth per-session grant | 不做 | 依赖 T5 |
| SSE 旧传输 | 不做，只 `stdio` + streamable `http` | 新 server 不再需要 sse |
| modern `server/discover` 协商 | 不做，直接 legacy `initialize` | demo/绝大多数 server 都支持；可后置 |
| 机器级 `_internal` 并集 / union ledger | ✅ T3 已做：`.agents/.internal/tools/` + `.union.json` 账本 | 沙箱内 flock reconcile |
| `${VAR}` 从进程环境解析（builtin） | 不做 | 我们只有用户 server，统一 vault-only |

## 8. 迁移自 dsalpha 的包清单（issue #34）

- `assets/mcp/<pack>.json`（`a-share` / `alternative_data` /
  `langalpha_market_data` / `sec-filings` / `yfinance` / `quant-mcp`）是**包清单**：
  一个文件挂该包的全部 server（`transport` / `command` / `args` / `env` /
  `url`），带 `enabled` / `requires` / `reason`。它们没有顶层 `transport`，所以
  `mcp_presets::load_presets` 会把它们跳过，不会误进工具面。
- 包清单的 server 有两条落地路径，**都不是控制面 spawn**：
  - 走**插件安装**（`POST /api/v1/plugins/bundled/{pack}/install`）：安装器把带
    `sandbox` 块的 server 直接装进该用户的沙箱并在沙箱里跑一次 `tools/list`
    （ADR 0054，见 §9）。
  - 走**沙箱 sidecar**（`mcp_stdio_bridge`）：`ROOSTBOT_MCP_SIDECAR=1` +
    `ROOSTBOT_MCP_SIDECAR_PACKS=<pack>` 才动作；启动失败只跳过该 server，
    并留 pack/server 的 error 日志。**带 `sandbox` 块的 stdio 条目会被跳过**
    （`attach_sidecar_packs_with`）：它们归安装器管，sidecar 再起一份就成了两个
    进程抢同一份状态 / 端口。
- 新增的可选字段（P0，#253）：
  - `process`：多条逻辑 server 共享同一个 stdio 进程（`command`/`args`/`env`
    必须一致）；配合 `expose` 把一份 server 的工具分给多个 connector。
  - `expose`：只把列出的工具注册进工具面；空 = 全量（迁移包兼容）。
  - `tool_exposure_mode`（包级）：`summary`（默认，描述压成一行）/ `full`。
  - `startup_timeout_secs`（包级）：首次 `initialize` 的等待上限；uvx/npx 首次
    下载依赖比本机进程慢，缺省沿用 5s 发现超时。
- `yfinance` 是 P0（#253）选定的可运行包：
  `uvx --from yfinance-mcp==0.1.2 --with 'mcp<2' yfinance-mcp`（`mcp` 2.x 把
  FastMCP 改名，必须钉 `<2`）。4 个 connector（`yf_price` / `yf_market` /
  `yf_fundamentals` / `yf_analysis`）共享一个进程，各自 `expose` 一组工具。
  启用方式见 manifest 的 `reason`；部署环境访问不了 `*.finance.yahoo.com` 时
  只能验到调用链，拿不到行情。
- `assets/mcp/servers/<pack>/` 是从 dsalpha 拷来的 Python 入口文件，**不能
  单独运行**（依赖 dsalpha 仓库根的 `mcp_servers/` / `data_client/` 等包），
  依赖与启动命令见各子目录 README。`yfinance` 的 manifest 已改为用 uvx 拉起
  打包好的 server，不再指向这些文件。
- 5 个包默认全部 `"enabled": false`：本仓没有这些 Python/Node 依赖与 key。
  `GET /api/v1/mcp/presets` 会列出它们并带 `disabled_reason`；禁用的预设
  **不注册、不拨号**。包 / 工具数 / 技能数 / 缺什么的完整表见
  `docs/design/mcp-connectors.md` §11。
- `quant-mcp` 是唯一的例外：`"enabled": true`。它不需要预置 URL 或本机依赖——
  每台 server 都带 `sandbox` 块，装插件时在用户沙箱里自己拉源码、装依赖、起进程
  （§9）。

## 9. `placement` 与 `sandbox`：插件安装即沙箱落地（ADR 0054）

包清单里的 server 条目从 ADR 0054 起多两个可选键。**控制面永远不 spawn MCP
进程**；`sandbox` 只是"怎么在用户沙箱里把它装起来"的声明，由
`plugin_sandbox::ServerSandboxSpec::parse` 在 `plugin_fanout` 里解析并执行。

```jsonc
{
  "servers": {
    "news": {
      "transport": "http",
      "url": "http://127.0.0.1:50059/mcp",   // 沙箱内的地址
      "placement": "sandbox",
      "expose": [],
      "sandbox": {
        "source": { "git": "https://github.com/JingxuanC/news-mcp", "rev": "main" },
        "install": [ ["uv", "venv", "${SERVER_ROOT}/.venv"] ],
        "start":   [ ["${SERVER_ROOT}/.venv/bin/python", "${SERVER_ROOT}/server.py",
                      "--host", "127.0.0.1", "--port", "50059"] ],
        "health":  { "tcp": "127.0.0.1:50059", "timeout_s": 180, "interval_s": 2 },
        "env":     { "PYTHONUNBUFFERED": "1" }
      }
    }
  }
}
```

字段：

| 键 | 形状 | 语义 |
|---|---|---|
| `placement` | `"host"` / `"sandbox"` | 缺省：有 `sandbox` 块 ⇒ `sandbox`，否则按 transport 规则（stdio 只能沙箱，http/sse 控制面） |
| `sandbox.source.git` | string | 上游仓库；有它时 `${SERVER_ROOT}` = `${PLUGIN_DATA}/servers/<key>` |
| `sandbox.source.rev` | string? | 分支 / tag / commit SHA；缺省 HEAD |
| `sandbox.install` | argv[][] | 顺序执行，非 0 退出即该 server 失败；单条 600 s，整包 1800 s |
| `sandbox.start` | argv[][] | 每条命令一个 `setsid` 后台进程：pidfile `${PLUGIN_DATA}/run/<key>.<n>.pid`，日志 `${PLUGIN_DATA}/logs/<key>.<n>.log`。起完会等 1.5 s 确认子进程没退出，否则这台报 `failed`（不是 `installed`）。`force` 重跑会先按进程组停掉旧进程再起 |
| `sandbox.health.tcp` / `.http` | 二选一 | 轮询探活；`timeout_s` 缺省 120（上限 900）、`interval_s` 缺省 2（上限 30） |
| `sandbox.env` | string→string | 进 install/start 的环境变量；名字像密钥（含 TOKEN/KEY/SECRET/PASSWORD/PASSWD/CREDENTIAL）的值**必须**写 `${vault:NAME}`，写字面值会被直接拒绝 |

- 命令是 **argv 数组，不经 shell**。要 shell 语义就自己写 `["sh","-lc","..."]`。
- 三个路径变量只在这台 server 的 argv 里展开，且只在沙箱侧有意义：
  `${PLUGIN_ROOT}`（插件包树）、`${PLUGIN_DATA}`（跨版本保留的数据）、
  `${SERVER_ROOT}`（有 git 源时的源码树，否则等于 `${PLUGIN_ROOT}`）。
- `install` / `start` / `source` 全缺 ⇒ 该 server 只是**声明**，安装器不动它
  （向后兼容：`a-share` / `alternative_data` / `langalpha_market_data` /
  `sec-filings` / `yfinance` 都是这种，靠 sidecar 或 uvx/npx 现取）。
- 幂等：`${PLUGIN_ROOT}/.provisioned` 记 `content_hash` 与每台的终态；指纹没变且
  不带 `force` ⇒ 整条流程短路，一条命令都不跑，原样回放上次那份报告（含上次的
  失败）。`sandbox_unavailable` 不写指纹，下次工作区就绪会自动重跑。
- 报告状态分两层：
  - 整包 `provisioning.status`：`installed`（每台都是 `installed` 或 `skipped`）/
    `partial`（成了至少一台，但也有失败或超时）/ `failed`（一台都没成，含全被
    `blocked_secrets` 挡住）/ `sandbox_unavailable`（这个部署没有执行面，不写指纹，
    下次重跑）。
  - 逐台 `provisioning.servers.<key>.status`：`installed` / `skipped`（清单里没有
    `sandbox` 块，安装器不碰）/ `failed` / `blocked_secrets`（`${vault:NAME}` 在
    vault 里没有值，宁可不动）/ `timeout`（整包预算用光，可重跑）。
- 两个开关，不是一个：
  - `ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off` 关掉安装期的沙箱落地（本机制）。
  - **执行面本身得可用**，否则永远是 `sandbox_unavailable`：`local` provider 默认
    禁用（宿主进程没有隔离），自托管 / 开发机要 `ROOSTBOT_ALLOW_LOCAL_EXEC=1`；
    docker / daytona 走各自 provider（`ROOSTBOT_SANDBOX_PROVIDER`）。
- 端口：v1 **不分配、不仲裁**，由包作者写死；同一沙箱里所有包共用一个网络命名
  空间，作者必须自己保证不撞车（`quant-mcp` 就是这么把 `causal-chain` 挪到
  50060、`kronos` 挪到 50061 的）。

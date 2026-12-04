# quant-mcp

JingxuanC 的量化 MCP 伞包：把 11 个独立仓库的 MCP 服务收进同一个插件目录。

从 ADR 0054 起，这个包**不再要求你先在控制面把服务跑起来、再配
`ROOSTBOT_*_MCP_URL`**。安装这个插件（`POST /api/v1/plugins/bundled/quant-mcp/install`）
会在**你自己的沙箱**里逐台拉源码、装依赖、起常驻进程，然后跑一次 `tools/list`
把工具快照读回来。控制面一个 MCP 进程都不 spawn。

- 沙箱外没有任何 `ROOSTBOT_ASTOCK_MCP_URL` 之类的开关；本清单 11 台一个 `url_env`
  都没写，`url` 直接就是沙箱内的 `http://127.0.0.1:<port>/mcp`。
- 装完想知道成没成：`GET /api/v1/plugins`（或 `…/quant-mcp`）的 `provisioning`
  字段，或 `POST /api/v1/plugins/quant-mcp/provision`（`{"force": true}` 重跑）。
- 两个开关，不是一个：`ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off` 关掉安装期落地；
  **执行面本身还得可用**——`local` provider 默认禁用，自托管 / 开发机要
  `ROOSTBOT_ALLOW_LOCAL_EXEC=1`，docker / daytona 走各自 provider。执行面不可用时
  报告里是 `sandbox_unavailable`，安装仍是 201：装不上不是"报错"，是"等执行面"。

清单本体（每台的 `source.git` / `install` / `start` / `health`）在
[`assets/mcp/quant-mcp.json`](../../mcp/quant-mcp.json)；字段语义见
[`assets/mcp/README.md`](../../mcp/README.md) §9 与
[`docs/adr/0054-plugin-sandbox-mcp-provisioning.md`](../../../docs/adr/0054-plugin-sandbox-mcp-provisioning.md)。

## 11 台各自是什么状态

`VERIFIED` = 命令与端口是从该仓库**实际源码里读出来**的（argparse / Makefile /
`package main` / `[console_scripts]`），不是猜的。
`UNVERIFIED` = 清单写的是这个仓库唯一可能的路子，但**在沙箱里跑不通或没跑过**。

| server | 传输 | 端口 | 怎么落地 | 状态 |
|---|---|---|---|---|
| `astock` | http | 50052 | `uv venv` + `uv pip install -r requirements.txt`；`server.py --host 127.0.0.1 --port 50052` | VERIFIED（源码）／未在沙箱跑过 |
| `global` | http | 50058 | 同上，端口 50058 | VERIFIED（源码）／未在沙箱跑过 |
| `news` | http | 50059 | **零第三方依赖**，只 git clone，`python3 server.py --port 50059` | VERIFIED |
| `causal` | http | 50057 | `uv venv` + `pip -r`（numpy/scipy/statsmodels/sklearn） | VERIFIED（源码）／未在沙箱跑过 |
| `causal-chain` | http | **50060** | **零第三方依赖**，只 git clone | VERIFIED（源码）；端口从默认 50058 挪开 |
| `factor-miner` | http | 50053 | `uv venv` + `pip -r`，**含 torch / lightgbm / pyarrow / tables** | UNVERIFIED（体积与时长） |
| `kronos` | http | **50061** | `uv venv` + `pip -r`，**含 torch + chronos-forecasting**，首次调用还要从 HuggingFace 拉权重 | UNVERIFIED（体积、时长、HF 可达性）；端口从默认 50059 挪开 |
| `chanlun` | stdio | — | 沙箱里先装 rustup，再 `cargo build --release --locked` | UNVERIFIED（见下） |
| `wechat` | stdio | — | **只有 `source`，装不起来**：上游仓库缺 `cmd/wechat-mcp`（会被 clone 下来并报 `installed`，但工具面里不会有工具） | UNVERIFIED（上游缺陷） |
| `causal-memory` | stdio | — | 下载 v0.10.0 release 单文件二进制到 `${PLUGIN_DATA}/bin` | VERIFIED（资产与二进制内容都核过） |
| `anchor` | stdio | — | 下载 v0.4.0 的 `anchor_0.4.0_linux_<arch>.tar.gz` 并核对 `checksums.txt`，再 `anchor init` 一个专用 state 目录 | VERIFIED（资产、checksums、init/serve flags 都核过） |

### 端口为什么和某些仓库的 README 不一样

`global-data-mcp` 和 `causal-chain-mcp` 的默认端口**都是 50058**，`news-mcp` 和
`kronos-mcp` 的默认端口**都是 50059**。11 台装进同一个沙箱共用一个网络命名空间
就必然撞车，而 ADR 0054 v1 明确不做端口分配/仲裁（端口由包作者写死）。所以本包
保留了 `global`=50058、`news`=50059 这两个"生产里已经在用"的值，把
`causal-chain` 挪到 50060、`kronos` 挪到 50061，并且在 `start` 里显式传 `--port`
（4 个 Python 服务都支持这个 flag）。**如果你自己改了端口，改完要同步改 `url`
和 `health`，三处必须一致。**

标准库那两台（`news` / `causal-chain`）用镜像自带的 `python3`；其余 5 台 Python
服务各自在 `${SERVER_ROOT}/.venv` 里装依赖，不污染镜像的 `/opt/roostbot/venv`。

### 装不成 / 不保证的部分（诚实清单）

- **`wechat` 现在一定装不成。** `github.com/JingxuanC/wechat-mcp` 的 `Makefile`
  要 `go build ./cmd/wechat-mcp`，但那个目录**根本没有提交**（仓库 17 个文件
  全在 `internal/` 下，全仓没有一个 `package main`），也没有任何 release。所以本包
  只留了 `source`，`install` / `start` 故意不写——不会编一条注定失败的
  `go build`，也不会起一个不存在的进程。**注意这会有一个假阳性**：`source` 单独
  存在就已经算"有活要干"，安装器把仓库 clone 下来、没有命令要跑，于是报告里这台
  是 `installed`；紧接着的 `tools/list` 必然失败（没有可执行文件），工具面里
  不会有 `wechat_*`。判断标准看**工具有没有出现**，不要只看
  `servers.wechat.status`（这是 ADR 0054 v1 缺"声明式不可装"表达的后果）。
  等上游补上 `cmd/wechat-mcp`，在这里给它加 `install`（先装 Go 工具链，镜像里
  没有 go）和 `start` 即可，不用改别的地方。
- **`chanlun` 大概率超时。** 沙箱镜像没有 cargo，只能先装 rustup 再编译；它的
  `[profile.release]` 是 `lto = "thin"` + `codegen-units = 1`，从零编译 4 个 crate
  很容易超过单条 `install` 的 **600 s** 上限。超了会报 `timeout` 且可重跑（cargo
  会增量接着编）。另外它 `serve` 起来后**数据仓是空的**：这个仓库没有随附行情数据，
  `bootstrap --from <旧 Windows 数据仓>` 需要你自己提供数据源，所以
  `data_health` 会一直说"没数据"，那不是 bug。
- **`kronos` / `factor-miner` 很重。** 都要装 CPU 版 torch（数百 MB），
  `factor-miner` 还要 lightgbm / pyarrow / tables / mootdx，`kronos` 首次工具调用
  会从 `huggingface.co` 拉 `NeoQuasar/Kronos-small` + tokenizer。整包 `install`
  预算只有 **1800 s**，所以 11 台一次装到底很可能在最后几台报 `timeout`——这不是
  坏了，用 `{"force": true}` 再调一次 `POST …/provision` 会接着补（`cargo` /
  `uv` 都是增量）。
- **`factor-miner` 的 qlib / Redis 路径不可用。** 它 `requirements.txt` 里 qlib 是
  可选的，Redis 也不在沙箱镜像里；依赖这两样的工具会失败，其余因子计算/回测工具正常。
- **`global` 的 FRED 工具需要 `FRED_API_KEY`。** 没配时只有那一个工具报错，服务本身
  能起来。本包没有替你声明这个 secret；要用就在装完之后把 key 放进该工作区的
  MCP vault。
- **三个服务未配 license ⇒ 开放模式。** `astock-data-mcp` / `factor-miner-mcp` /
  `kronos-mcp` 都读 `MCP_LICENSE_FILE`：**不设** = 开放模式（本地/内网是显式选择），
  **设了但文件坏了** = 拒绝启动。本包不设，所以三台都是开放模式；需要鉴权请自己
  在沙箱里把 license 文件放到位并把这个变量加进对应的 `sandbox.env`。
- **镜像里没有 cargo / go / conda / pipx / rye。** 只有 ubuntu 24.04 +
  python3（24.04 自带 3.12）+ `python3-venv` + pip + `uv 0.5.11` + node 24 + npm/npx +
  git + jq + curl + build-essential。写新的 `install` 时按这个来。
- **安装期需要出网**：`github.com`（拉源码与 release 资产）、`pypi.org`（Python
  依赖）、`huggingface.co`（kronos 权重）。断网的沙箱里，只有
  `news` / `causal-chain` 这种零依赖的能装成。

### `causal-memory` 为什么用 release 二进制而不是 pip

PyPI 上 `causal-memory==0.10.0` 的 Linux wheel 只有
`cp39-abi3-manylinux_2_28_x86_64`——**没有 linux aarch64 轮子**，arm64 沙箱会退化成
从 sdist 编译，需要 Rust 工具链，必挂。GitHub release 里 `linux-x86_64` 与
`linux-aarch64` 两个 tarball 都在（各含一个 `causal-memory` 可执行文件，glibc
动态链接），所以清单里用 `uname -m` 选一个下载，两条路径都能成。裸跑它就是 stdio
MCP server（17 个工具）。

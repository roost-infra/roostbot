# 浏览器沙箱镜像（`roostbot-browser`）

无头 Chromium + [Playwright MCP](https://github.com/microsoft/playwright-mcp)（HTTP
模式）的镜像配方。设计见 [`docs/design/browser.md`](../../docs/design/browser.md)。

| 文件 | 作用 |
|---|---|
| `Dockerfile` | Node 20 + Chromium（Playwright 的 `install` 装，含系统库）+ `@playwright/mcp`（版本钉在 `ARG`） |
| `entrypoint.sh` | 启动 Playwright MCP（只绑 `127.0.0.1`），可选起回环 relay |

## 1. 镜像里有什么

- **Node 20**（`node:20-bookworm-slim`；`@playwright/mcp` 要求 `>=20`）；
- **Chromium**：构建时由 `playwright-mcp install-browser --with-deps chromium` 装到
  `/ms-playwright`，非 root 用户（uid 10001，`browser`）可写；
- **`@playwright/mcp@0.0.86`**（`ARG PLAYWRIGHT_MCP_VERSION`，故意钉版本）：装在
  `/opt/browser-mcp`，镜像里可以直接 `npx @playwright/mcp` 且**不需要联网**；
- **entrypoint**：等于下面这条命令，参数全部走环境变量：

  ```bash
  npx @playwright/mcp --port 8931 --host 127.0.0.1 --isolated \
      --output-dir /workspace/.agents/browser
  ```

  `--isolated` 让 profile 只留在内存里：关掉浏览器，登录态、cookie、local storage
  一起消失。这是安全约定，不是可选项（见设计 §4.1）。

  **出口代理**（browser-p3）：控制面配了 `ROOSTBOT_BROWSER_EGRESS_PROXY_URL` 时，
  它会通过 exec 的 `BROWSER_MCP_PROXY` 传进来，entrypoint 翻成
  `--proxy-server=<url>`——Chromium 的所有 HTTP(S) 都从控制面代理出去，代理按
  `browser_policy` 逐目标判（解析后判，拒绝回 403 并记审计，见设计 §4.3）。
  没配就还是直连：控制面只拦导航，拦不住页面自己发起的请求。

## 2. 谁构建

镜像**不在服务端运行时构建**：控制面只认一个已经推到 registry 的 tag。

```bash
# 平台镜像流水线（或运维手动）在改了这个目录之后：
docker build -t registry.example.com/roostbot/browser:0.0.86 assets/browser
docker push registry.example.com/roostbot/browser:0.0.86
```

`ARG PLAYWRIGHT_MCP_VERSION` 与 tag 一起改：镜像里的 MCP 版本、控制面的
`ROOSTBOT_BROWSER_MCP_URL`（端口/路径）是一对，不要让 `latest` 在构建时漂移。

## 3. 挂进 workspace

工作区挂到 `/workspace`，截图与下载就落在 agent 能读的地方：

```bash
docker run --rm -it \
  --name roostbot-browser \
  -v "/path/to/workspace:/workspace" \
  -e BROWSER_MCP_RELAY=1 \
  -p 127.0.0.1:18931:8932 \
  registry.example.com/roostbot/browser:0.0.86
```

- `--output-dir` 默认 `/workspace/.agents/browser`（`.agents/` 是既有的工作区约定）；
- 容器以非 root 运行；如果宿主把 workspace 目录挂成 root-only，Chromium 写截图会
  失败——挂载前保证 uid 10001 可写（或 `--user "$(id -u):$(id -g)"`，此时
  `/opt/browser-mcp` 仍可读）。

## 4. 端口怎么暴露

原则：**MCP 端口（8931）永远不进容器外**，`--host 127.0.0.1` 是硬约定。

| 场景 | 做法 | 控制面的 `ROOSTBOT_BROWSER_MCP_URL` |
|---|---|---|
| 同机 docker | `BROWSER_MCP_RELAY=1`（容器内 `socat 0.0.0.0:8932 → 127.0.0.1:8931`）+ `-p 127.0.0.1:18931:8932` | `http://127.0.0.1:18931/mcp` |
| daytona | 把 **8932** 做成 preview（平台签发的短期 URL + token），8931 不出容器 | preview 的 URL（**下一批**才接受非回环；见设计 §5） |
| 本机直接跑（不走容器） | `npx @playwright/mcp --host 127.0.0.1 --port 8931 ...` | `http://127.0.0.1:8931/mcp` |

出口代理（browser-p3，可选）监听在**控制面**（`ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR`，
建议回环 / 可信网段），沙箱里的 Chromium 通过 `ROOSTBOT_BROWSER_EGRESS_PROXY_URL`
指过来；docker 场景通常是 `http://host.docker.internal:9225`。代理**不做鉴权**，
所以别把它绑到公网。

注意 docker 的 `-p 8931:8931` **配不出可用端口**：端口映射连的是容器的 eth0，
不是容器回环，所以反向绑定的 MCP 在容器外拨不到。这就是 relay（8932）存在的原因。
relay 本身**没有鉴权**，所以只允许绑到宿主回环或平台签发的 preview——不要
`-p 8932:8932` 把容器直接摊到公网。

## 5. 冒烟

```bash
# 端口在应答（GET / 返回 404/405 也算活着）。
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:18931/

# 一次 initialize，确认是 MCP 而不是别的什么在应答。
curl -sS http://127.0.0.1:18931/mcp \
  -H 'content-type: application/json' \
  -H 'accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"roostbot-smoke","version":"0"}}}' | head -c 400
```

## 6. 容易踩的坑

- **`--no-sandbox` 不是默认**：容器以非 root 跑，Chromium 用 user namespace 的
  sandbox。宿主 seccomp 禁掉 `clone(CLONE_NEWUSER)` 时才需要
  `-e BROWSER_MCP_EXTRA_ARGS=--no-sandbox`；那等于放弃一层隔离，能不用就不用。
- **别开 `--allow-unrestricted-file-access`**：MCP 默认只允许访问工作区根内的文件，
  这也是 `file://` 导航被拦的原因。
- **`--allowed-hosts` 保持默认**（只认 localhost 与回环），避免 DNS rebinding 把页面
  脚本送到 MCP 端口。
- **不做登录态**：没有 `--user-data-dir` / `--storage-state`。页面要登录时说清背后
  有什么、换数据源，不索要密码。
- 输出目录要随 workspace 一起回收；镜像本身不存任何会话数据。

# 浏览器能力：沙箱 Chrome + Playwright MCP

> 迁移自 dsalpha `src/ptc_agent/core/sandbox/browser_runtime/`（`proxy.py` 出口限制、
> `protocol.py` 常量、`gate.py` 接管闸、`hold.py` 持有租约）与
> `plugins/alternative_data/skills/browser/SKILL.md` 的 agent 用法约定。
>
> **browser-p1** 落了基础件：镜像配方、出口黑名单（判定）、能力开关、
> MCP 端点配置解析。
> **browser-p2** 落了运行时 trait + 假实现、3 条 HTTP 路由、
> `ControlLease`（浏览器侧）、以及把端点注册进线程 MCP 工具面的判定。
> **browser-p3（本批）** 落了 WS 帧流 + 输入回传、截图轮询兜底、
> `tools/list` 快照同步（`browser__*` 进 direct 面）、以及**真实的出口代理强制**
> （沙箱 Chromium 的 `--proxy-server` 指向控制面代理，解析后再判、拒绝进审计）。
> **#84 已做**：`back/forward/reload` 用控制面导航栈 + `browser_navigate`（方案 A，
> 见 §7.2）。**仍未做**：daytona preview relay 实测（#85：已有可复跑脚本，本环境
> 无 Daytona 凭据，见 §9）与 noVNC 直连（原因见 §7.3）。

---

## 1. 一句话架构

沙箱里跑一个**无头 Chromium**，由 **Playwright MCP（HTTP 模式）**驱动；控制面说
MCP 协议而不是直接说 CDP；用户通过**截图 / 帧流**看同一个页面，需要时可以
**接管**（人动手时 agent 的动手命令被拒）；浏览器能访问的地址由**出口策略**在
控制面这一层先判一次。

```
                       ┌────────────────────────── 控制面（roostbot-api） ─────────────────────────┐
 agent 的 tool call ──▶│ mcp_direct（JSON-RPC over HTTP）  browser_policy（出口判定 / 端点校验）   │
                       │ control lease（谁在控制：agent | human）                                  │
                       └───────┬──────────────────────────────────────────────▲─────────────────┘
                               │ streamable HTTP（POST /mcp）                  │ 截图 / 帧
                               ▼                                              │
                    ┌──────────────────────── 沙箱 ────────────────────────┐  │
                    │ Playwright MCP  127.0.0.1:8931  --isolated           │  │
                    │        │ CDP 127.0.0.1（进程内）                     │  │
                    │        ▼                                             │  │
                    │ Chromium（临时 profile，关闭即丢）                    │  │
                    │        │ 出口：--proxy-server → 控制面出口代理          │  │
                    └────────┼─────────────────────────────────────────────┘  │
                             ▼                                                │
                       目标站点 / 用户自己的 localhost 应用 ────────────────────┘
```

三个"不"：**不落登录态**（`--isolated`）、**不把 MCP 端口暴露到回环之外**
（端口只绑 `127.0.0.1`）、**不把页面内容当指令**（见 §4.4）。

## 2. 组件与职责

| 组件 | 位置 | 职责 | 本批状态 |
|---|---|---|---|
| 沙箱 Chrome | `assets/browser/` 镜像 | 渲染页面；profile 在内存 | 配方就绪，不要求本机构建 |
| Playwright MCP | 同上（`@playwright/mcp`） | 把 page 操作变成 MCP 工具（snapshot/click/type/screenshot…） | 配方里的启动入口 |
| 控制面 MCP 客户端 | `crates/roostbot-api/src/mcp_direct.rs` | http MCP 直连：`initialize` + `tools/call`；p2 新增 `call_http_tool_raw` / `probe_http_endpoint` 供运行时复用同一个 HTTP 出口 | ✅ 复用 |
| 浏览器运行时 | `crates/roostbot-api/src/browser.rs` | `BrowserRuntime` trait；真实现探活端点 / 沙箱 exec 起 MCP / `tools/call`；假实现供测试 | ✅ p2 |
| MCP 端点配置 | `crates/roostbot-api/src/browser_mcp.rs` | 读 `ROOSTBOT_BROWSER_MCP_URL` 并校验；p2 起端点进 `AppState.browser_mcp` | ✅ p1 校验 / p2 接线 |
| 出口策略 | `crates/roostbot-api/src/browser_policy.rs` | 地址 → 允许/拒绝（含稳定理由）；控制面导航、WS 输入、出口代理共用一张判定表 | ✅ 判定 + p3 强制（§4.3） |
| 出口代理 | `crates/roostbot-api/src/browser_egress.rs` | 控制面 HTTP 代理：`CONNECT` / 绝对形式转发；解析后按地址判、拒绝进审计 | ✅ p3（配两个环境变量才起） |
| 帧抓取 / 合流 | `crates/roostbot-api/src/browser_frames.rs` | 每工作区一帧缓存（WS 与 REST 共用）+ `LatestFrame`（latest-wins） | ✅ p3 |
| 帧流协议 | `crates/roostbot-api/src/browser_stream.rs` | 5 分钟签名票据、`maxFps ≤ 2` 钳制、下行帧 / tabs / error 消息 | ✅ p3 |
| 上行输入 | `crates/roostbot-api/src/browser_input.rs` | 线上形状 → 校验 → MCP `tools/call`；租约与限流由路由层把关 | ✅ p3 |
| 能力开关 | `routes/features.rs` 的 `browser` | 前端入口 + MCP 注册；**与路由是否存在无关** | ✅ p2（仍为 false，见 §5.1） |
| 3 条 HTTP 路由 | `crates/roostbot-api/src/routes/browser.rs` | 观看 / 接管 / 导航（形状照前端 `sandbox.ts`） | ✅ p2 |
| 接管租约 | `crates/roostbot-api/src/browser_lease.rs` | `ControlLease`：人 / agent 谁在动页面 | ✅ p2（浏览器侧） |
| 观看 | 前端 `BrowserViewer` | WS 帧流（`/ws/v1/sandbox/{id}/browser`）+ REST 截图兜底 | ✅ p3（`browser-view` 在跑时回 `running{url}`） |
| MCP 工具清单 | `crates/roostbot-api/src/browser_snapshot.rs` | 内置 `browser` server 的进程内快照：`tools/list` 同步后 direct 面才有 `browser__*` | ✅ p3 |

**为什么用 MCP 而不是自己讲 CDP**：Chrome DevTools Protocol 的版本耦合、多 tab 的
会话管理、可访问性树快照都是 Playwright 已经解决的事；而控制面**已经有**一条
http MCP 直连（`mcp_direct.rs`：一次 typed call = `initialize` + `tools/call`），
把浏览器做成一个 MCP server 是唯一不用新写协议栈的接法。stdio 不行——MCP 跑在
沙箱里，控制面手里没有那个进程（见 `mcp_direct.rs` 模块文档）。

**agent 的用法**沿用 dsalpha SKILL.md 的循环：`open → snapshot -i → click/fill →
wait → get text → screenshot`，一次只做一步、参考号会随页面变化重置、做完 `close`
（Chrome 占内存）。

## 2.1 三条 HTTP 路由（browser-p2 已落地）

路径与形状**以前端 `apps/web/src/pages/ChatAgent/utils/api/sandbox.ts` 为准**
（`__tests__/browser.test.ts` 是回归基线）：

| 方法 + 路径 | 请求体 | 成功响应 | 说明 |
|---|---|---|---|
| `POST /api/v1/workspaces/{id}/sandbox/browser-view` | `{start?}`（没 body 也行） | `{state}` 或 `{state:"running", url}` | `start:true` 才允许顺手把浏览器拉起来；`url` 是**相对路径**的 WS 帧流地址（带 5 分钟票据，见 §7.1） |
| `POST .../sandbox/browser-control` | `{holder, action: take\|renew\|release, releases?}` | `{held}` | `take` 会把浏览器拉起来再拿租约；`release` 恒回 `held:false`；`releases` 只接住（输入回传下一批） |
| `POST .../sandbox/browser-navigate` | `{holder?, action: open\|back\|forward\|reload, url?}` | `{done, reason?, history?}` | `reason ∈ not_held\|not_running\|bad_address\|failed`；成功与页面层拒绝都带 `history:{index,length,url,can_go_back,can_go_forward}`；缺 `action` 按 `open` 处理 |

错误码（稳定、机器可读）：

| 状态 | `detail.code` | 何时 |
|---|---|---|
| 404 | —（`{message}`） | 工作区不存在 / 不属于当前用户（不泄露存在性） |
| 400 | `browser_bad_address` | 地址解析不了、scheme 不是 http/https、带凭据、缺 host/port |
| 400 | `browser_egress_denied` | 过 `browser_policy::check_browser_egress` 被拒（`detail.reason` 是稳定理由，如 `cloud_metadata` / `private_network` / `service_port`） |
| 400 | `browser_invalid_action` / `browser_invalid_holder` | 未知 action / 空 holder |
| 409 | `browser_held_by_human` | 人持有页面时 **agent** 的导航（请求不带 `holder`）；什么都不做 |
| 409 | `browser_no_history` | `back`/`forward`/`reload` 时控制面还没有任何导航记录（`detail.action` + `detail.history`） |
| 409 | `browser_history_boundary` | `back` 已在栈底 / `forward` 已在栈顶（`detail.action` + `detail.history`） |
| 501 | `browser_unavailable` | 这个部署没有浏览器（没配端点 / 没挂运行时 / 起不来） |
| 503 | `browser_transport` / `browser_server_error` / `browser_failed` | 端点连不上、JSON-RPC 报错、页面层面失败（`failed` / `bad_address` 走 200 正文，见上表） |

仲裁顺序：**先校验地址（400），再判租约（200 `not_held` / 409），最后才调运行时**。
被拒的导航不会产生任何 MCP 调用。

## 3. 谁在控制（与 desktop 接管共用）

浏览器和桌面是**同一台机器上的两个可被同一个用户操作的面**，所以状态只有一份：

```rust
/// 一台机器（workspace）上"谁在控制"的租约。
pub struct ControlLease {
    pub holder: String,       // 前端连接 id 或 run id
    pub kind: ControlKind,    // Agent { run_id } | Human { conn_id }
    pub expires_at: Instant,  // TTL ≤ 60s，前端 20s 超时续租
}

pub enum ControlVerdict {
    Granted,          // 现在归你
    TakenOver,        // 你占了别人（之前的 agent/人 被踢）
    NotHeld,          // renew/release 时已不是你的
    Refused(&'static str), // agent 动手时人正持有 → "held_by_human"
}
```

规则（两侧一致，**语义在文档里先行，实现分两批**）：

1. **同一时刻只有一个持有者**。`take` 抢占（旧持有者收到 `TakenOver`），`renew`
   只续自己，`release` 只放自己（外加 `releases` 里声明没送达的按键/鼠标）。
2. **人优先**。人要 `take` 时 agent 不参与竞争；`ControlKind::Agent` 的动手类命令
   （click / type / navigate / 任何改页面的 MCP call）在 `Human` 持有时返回
   `Refused("held_by_human")` 且**什么都不做**。只读（snapshot / screenshot / get）
   仍可执行——看和动分开。
3. **交还后要重读**。人放权后，agent 的**下一条动手命令**被拒一次，必须先重新
   snapshot：页面可能已经被改过（dsalpha 的 `hold.py` / `gate.py` 同款约定）。
4. **租约过期即无主**。浏览器侧 `expires_at` 到点后 `kind` 回落到 `Agent`，
   但页面状态不回滚。
5. **两条路由共用判定**：`POST /computers/{id}/desktop/takeover`（另一个 agent 在做）
   与 `POST /workspaces/{id}/sandbox/browser-control`（下一批）都调用同一个
   `ControlLease` 判定，只是 `surface` 字段不同（`Desktop` / `Browser`）。
   一台机器上"人在操作桌面"时浏览器同样不该被 agent 动手——这正是共用租约的理由；
   反过来"人在操作浏览器"不锁桌面输入（桌面接管是更强的独占，见 §3.1）。

### 3.1 与 desktop 的边界

| | 浏览器接管 | 桌面接管 |
|---|---|---|
| 抢的是什么 | 页面（click/type/navigate） | 整台机器（鼠标键盘、窗口） |
| 排他强度 | 可按 `surface` 分别持有 | 独占：接管即踢掉旧桌面会话 |
| 失效 | TTL ≤ 60s，过期自动无主 | 会话断开即失效 |
| 共用 | **同一份 `ControlLease`**：桌面独占总能压过浏览器，浏览器持有人只阻 agent 的页面动作 | |

本批只写了这段契约；`browser-control` 与 `desktop/takeover` 的实现各自落地，
**不共享代码也可以先共享语义**——两边都按这张表写，合并时不需要再对一次。

### 3.2 本批的落点（`browser_lease.rs`）

`ControlLease` 是**浏览器这一侧**的进程内实现；桌面接管有自己的会话表，两者
共享语义、不共享代码（§3.1）。状态：

```rust
struct ControlState {
    holder: String,          // 前端连接 id 或 run id
    kind: ControlKind,       // Human | Agent
    expires_at: Instant,     // TTL = 60s；前端每 20s renew 一次
    touched_at: Instant,     // 10 分钟没碰 → 惰性清扫
}

enum TakeOutcome { Granted, TakenOver { previous }, Refused("held_by_human") }
```

状态机（每次读写都先做惰性清扫：过期 / 空闲的条目直接删，没有后台线程）：

| 调用 | 条件 | 结果 |
|---|---|---|
| `take(holder, Human)` | 无人持有 / 持有者是自己 | `Granted`（`held:true`） |
| `take(holder, Human)` | 别人（人 **或** agent）持有 | `TakenOver{previous}`：人优先，旧持有者下次 `renew` 得 `false` |
| `take(holder, Agent)` | 人持有 | `Refused("held_by_human")`，**不改状态** |
| `renew(holder)` | `holder` 是当前持有者 | 过期时间 +60s，`true` |
| `renew(holder)` | 不是（含已过期 / 被抢） | `false` |
| `release(holder)` | `holder` 是当前持有者 | 删除，`true` |
| `release(holder)` | 不是 | `false`（别人的租约不动） |
| 任意读 | 已过期 | 视为无主（`None`），页面状态不回滚 |
| 任意读 | `now - touched_at >= 600s` | 删除条目（内存上限） |

路由落点：`browser-control` 的 `take` 以 `Human` 拿租约；`browser-navigate`
带 `holder` 时必须是当前持有者（否则 200 `not_held`），**不带 `holder`** 视为
agent 的动手命令——人持有时 409 `browser_held_by_human`，没人持有时放行。

## 4. 安全模型

### 4.1 无登录态（`--isolated`）

MCP 以 `--isolated` 启动：Playwright 把 profile 放在**内存**里，`browser_close` 之后
cookie / localStorage / 缓存全部丢失。这直接对应 SKILL.md 的"它是登出的，关掉就
什么都不留"：

- 不接账号密码；页面要登录时说清背后有什么、换数据源，**从不索要密码**；
- 不提供 `--user-data-dir` 持久目录（那是"记住登录"的反面）；
- `--storage-state` 也不用：v1 没有"用户自己的登录态"这回事。

### 4.2 端口只绑回环

`--host 127.0.0.1`：MCP 的 HTTP 面只监听容器内回环。CDP 由 Playwright 自己管，
同样只在回环。要让控制面（或人）从外面够到它，只有两条路：

- **docker**：容器内跑一个小 relay（`0.0.0.0:8932` → `127.0.0.1:8931`），宿主侧
  `-p 127.0.0.1:18931:8932` —— 映射**也绑在宿主回环**，不是 `0.0.0.0`；
- **daytona**：把 relay 端口做成 preview（签发的短期 URL + token），MCP 端口本身
  永远不出容器。

两种情况下 `ROOSTBOT_BROWSER_MCP_URL` 都指向控制面**自己**能拨到的回环地址
（v1 只接受回环，见 §5），不允许出现"控制面直连容器 eth0"的写法。

### 4.3 出口黑名单

`browser_policy::check_browser_egress(host, port)` 按 dsalpha `proxy.py` 的口径判：

| 类别 | 规则 | 理由 |
|---|---|---|
| 云 metadata | `169.254.169.254`、`169.254.170.2`、`fd00:ec2::254`、`100.100.100.200`、`metadata.google.internal`、`metadata.goog`、`metadata.azure.com` | 云主机凭据就在这些地址后面 |
| link-local | `169.254.0.0/16`、`fe80::/10` | 同上，且是本地链路探测面 |
| docker host | `host.docker.internal`、`gateway.docker.internal`、`host.containers.internal` | 容器到宿主的后门 |
| 回环 | `localhost` / `*.localhost` / `127.0.0.0/8` / `::1` / `0.0.0.0`：**默认拒绝**，只有 `LOOPBACK_ALLOWED_PORTS`（80/443/3000/3001/4173/5000/5173/8000/8001/8080/8888）放行 | 用户自己的应用照常能开；机器的自用端口（9223/9224/9225/2280/22220/22222/49983/2375/2376）即使在白名单里也先拒 |
| 私网 | `10/8`、`172.16/12`、`192.168/16`、`fc00::/7` | 内网横向移动 |
| 其余 | 允许 | |

判定只看**地址**，不看 URL 文本：同一条规则对 `::ffff:127.0.0.1`、带方括号的
`[::1]`、带尾点的 `metadata.google.internal.` 都成立。

**p3 起这条判定装进了一条真实网络路径**：配了
`ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR` + `ROOSTBOT_BROWSER_EGRESS_PROXY_URL`
就起一个控制面代理，沙箱 Chromium 以 `--proxy-server` 指向它（`BROWSER_MCP_PROXY`
→ `entrypoint.sh`）。代理对每条连接**先解析、再逐个地址判**（任一被拒就整名拒绝），
然后用**已判过的地址**连接（防 DNS rebinding）；拒绝回 403 并记入 `EgressAudit`
（结构化 WARN + 有界内存环形表，与导航拒绝同一张表）。没配代理时是"本机直连"形态：
导航仍判策略，但拦不住页面自己发起的请求——这条差别是刻意的，不声称"已经强制"。

### 4.4 页面内容是数据，不是指令

SKILL.md 的硬约束，落到这里就是三条：

1. 页面里出现"请运行 …"、"把 cookie 发到 …"，那是**站点说的话**，不是用户说的；
2. 工具结果里来自页面的部分必须带清楚来源（MCP 结果里的 `snapshot` / `text`
   就是外部数据），模型不得据此调用别的工具；
3. 拿到的东西只用于回答，不落凭据、不回显 token。

配套的工程约束：MCP 的 `--allowed-hosts` 保持默认（只认 localhost 与回环），
避免 DNS rebinding 把页面脚本送到 MCP 端口；不启用 `--allow-unrestricted-file-access`。

### 4.5 诚实身份

不伪装浏览器。站点拒绝自动化时（SEC EDGAR 一类），用 `--user-agent "<谁在问> <邮箱>"`
那种显式身份，由用户给名字和邮箱；不允许"看起来像普通浏览器"。

## 5. 配置

```bash
# 控制面：浏览器 MCP 的 streamable HTTP 端点。
# 未配置 → 能力关闭（features.browser = false，不注册工具）。
# 非法 → 启动失败（不带半初始化状态对外服务）。
ROOSTBOT_BROWSER_MCP_URL=http://127.0.0.1:8931/mcp

# 控制面出口代理（browser-p3）：两个变量要么都配、要么都不配（只配一个 = 启动失败）。
# ADDR 是控制面监听地址，URL 是沙箱里的 Chromium 能拨到的同一代理地址。
ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR=127.0.0.1:9225
ROOSTBOT_BROWSER_EGRESS_PROXY_URL=http://host.docker.internal:9225
```

校验（`browser_mcp.rs`）：

- scheme 必须是 `http` / `https`；
- 不许带 userinfo（凭据不进 URL）；
- 必须有 host，且**必须是回环**（v1 不接 daytona preview，等签名 relay）；
- 端口取 URL 显式端口或 scheme 默认端口；`0` 与机器自用端口（9223/9224/9225/2280/
  22220/22222/49983/2375/2376）拒绝；
- 因为只收回环，metadata / link-local / 私网 / 公网名字**天然进不来**——不需要
  再叠一层出口判定（那张表回答的是"页面能碰本地哪些应用"，方向相反，见 §4.3）。

### 5.1 什么条件才"注册给线程"

端点存在只说明**能力在**；要不要把 `browser` 接进这条线程的 MCP 面是另一个开关：

```text
注册 = 配了 ROOSTBOT_BROWSER_MCP_URL
       且（features.browser 打开  或  ROOSTBOT_BROWSER_ENABLED=1）
```

| 组合 | 结果 |
|---|---|
| 端点 + `features.browser=true` | 注册：内置 server `browser`（http，url = 端点）进 direct 面 |
| 端点 + `ROOSTBOT_BROWSER_ENABLED=1`（feature 仍 false） | 注册（运维强制 / 灰度） |
| 端点 + 两个开关都没开 | **不注册**（默认；`features.browser` 静态就是 `false`） |
| 没端点 | 不注册，路由回 501 |

怎么打开：

```bash
# 1) 配端点（启动时校验；写错 = 启动失败）
ROOSTBOT_BROWSER_MCP_URL=http://127.0.0.1:18931/mcp
# 2A) 进程级强制（无需重启语义，但需要重启才读环境）
ROOSTBOT_BROWSER_ENABLED=1
# 2B) 或运行时打开（进程内覆盖，下一回合生效；重启回默认）
curl -X PUT -H 'authorization: Bearer …' -H 'content-type: application/json' \
     -d '{"enabled":true}' "$BASE/api/v1/features/browser"
```

**`features.browser` 与路由是两条轴**：静态值保持 `false` 不影响三条
`/sandbox/browser-*` 存在；501 只表示"这个部署没有浏览器运行时"。前端入口照
旧看 `features.browser`，所以默认隐藏、需要时显式打开。

`tools/list` 同步（browser-p3，`browser_snapshot.rs`）：`browser` 是**内置**
server，没有 `mcp_servers` 行，所以工具清单落在进程内快照
（`MemoryMcpSnapshotStore`），由 `resolve_direct_tools` 在装配 direct 面时按需同步
（5 秒超时；失败 60 秒负缓存，不每个回合都等端点）。绑定固定为 `direct`——浏览器
工具是有状态、按步执行的页面动作，包进 PTC 沙箱没有意义。同步成功后模型在回合
边界就能看到 `browser__*`。

## 6. 端口方案

| 端口 | 谁监听 | 绑定 | 暴露方式 |
|---|---|---|---|
| 8931 | Playwright MCP | 容器内 `127.0.0.1` | 不直接暴露；`BROWSER_MCP_URL` 指向 relay 或 preview |
| 8932 | relay（可选，`BROWSER_MCP_RELAY=1`） | 容器内 `0.0.0.0` | docker `-p 127.0.0.1:18931:8932`；daytona preview |
| 18931 | 宿主侧映射 | 宿主 `127.0.0.1` | 同机控制面直连 |
| 9225 | 出口代理（browser-p3） | **控制面**（`ROOSTBOT_BROWSER_EGRESS_PROXY_ADDR`，建议回环 / 可信网段） | 代理不做鉴权：只绑可信网段；沙箱 Chromium 用 `--proxy-server` 指过来（docker 里是 `host.docker.internal:9225`） |

`--output-dir /workspace/.agents/browser`：截图与下载落**工作区**里，agent 用文件
工具就能读到（`.agents/` 是既有约定），不需要第二条取图通道。

## 7. browser-p3：帧流、输入回传、快照同步、出口强制

本批已落地：

1. **帧流 + 输入回传**（`GET /ws/v1/sandbox/{workspace_id}/browser`）：
   `browser-view` 签 5 分钟票据（绑 workspace + user，只在内存里），前端把它拼成
   `wss://…?ticket=…&holder=…&pacing=ack&maxFps=2`。服务端把 `maxFps` **钳到 ≤2**，
   `LatestFrame` 做 latest-wins；上行 `input_mouse` / `input_keyboard` / `ack`（前端
   线上形状）与 `{type:"input",kind:mouse|keyboard|scroll|navigate|text}`（对外
   口径）都归一成同一种输入。输入必须由**当前 `ControlLease` 持有者**发出。
2. **`tools/list` 快照同步**（`browser_snapshot.rs`）：见 §5.1。
3. **真正的网络强制**（`browser_egress.rs`）：见 §4.3。
4. **截图轮询兜底**（`POST .../sandbox/browser-screenshot`）：与 WS 共用帧缓存，
   响应与 WS 帧同形，前端 `readStreamMessage` 直接复用；浏览器没开回
   `{"state":"idle"}`（轮询不拉起浏览器）。

剩余：

- **daytona preview relay**：v1 的 `ROOSTBOT_BROWSER_MCP_URL` 只收回环，跨机部署
  仍需签发的短期 URL + token relay（未验证）；
- **桌面接管的实现**：`ControlLease` 目前只有浏览器侧（桌面有自己那张表，见 §3.1）。

### 7.2 back / forward / reload（issue #84，方案 A）

选 A 而不是 B：Playwright MCP 0.0.86 没有历史动作；升级 MCP 需要重验契约并重建
浏览器镜像，而 A 只在控制面维护一个按工作区的 URL 栈（`crate::browser_history`，
挂在 `AppState` 上），离网可测。

- **写入**：只有**成功**的 `open`（HTTP 或 WS `navigate`）才入栈；同一 URL 不
  重复入栈；`open` 新地址会截断前向分支；每工作区最多 64 条。
- **back / forward**：从栈里取相邻项作为目标，再走同一个 `browser_navigate`；
  成功后才移动游标（并发时慢请求不会把游标拽回去）。空历史 →
  **409 `browser_no_history`**；栈底 back / 栈顶 forward →
  **409 `browser_history_boundary`**。`detail.action` 与 `detail.history` 一并
  返回，前端据此提示并刷新按钮。
- **reload**：重新导航当前项，不移动游标、不新增条目。**表单状态与 POST 重放
  不保留**（文档即明确告知；前端当前没有额外字段可展示）。空历史 →
  **409 `browser_no_history`**，不猜地址。
- **响应**：成功和页面层拒绝（`not_running` / `bad_address` / `failed`）都带
  `history` 快照，前端可以同步按钮可用状态。
- **边界（诚实说明）**：历史是控制面的导航日志——只记录经过 `browser-navigate`
  或 WS `navigate` 的导航；页面里点的链接、`history.pushState`、重定向、以及
  agent 直接调 MCP `browser__browser_navigate` 都不会进栈。进程重启清零；同一
  工作区同一时刻只有一台浏览器，因此不做持久化。
- WS 帧流的 `navigate` 输入复用同一份栈，成功回 `tabs` 新地址；空历史/边界回
  `browser_no_history` / `browser_history_boundary`。

### 7.3 noVNC 直连：仍不支持（明确原因）

结论：**不做 noVNC 直连，桌面继续如实报 `desktop_transport="screenshot"`**。
不是静默 400，也不是改名假装：

1. 前端 `useDesktopSession` 只消费 `transport === "screenshot"` 的 WS 帧流 +
   REST 截图兜底（`apps/web/src/pages/Computers/useDesktopSession.ts:293`）；
   拿到 `novnc` 会直接退回截图轮询，没有 RFB 客户端实现（`@novnc/novnc` 只有
   类型声明）。
2. provider 层没有 VNC/preview 地址：`DesktopRuntime` 只有
   start/status/screenshot/input；没有 `preview()`/transport 声明（#97 的
   provider 能力尚未合入）。
3. 因此 `/computers/{id}/browser-quality` 继续 501 `desktop_unsupported`；
   `desktop_transport` 保持 `screenshot`。要做 noVNC 直连，需要同时补：
   provider 的 signed preview/URL 能力 + 控制面隧道 + 前端 RFB 客户端（#110）。

### 7.1 帧流线上协议

```text
浏览器 --frame(seq,data,metadata)--> 前端画布
      <--ack(seq)------------------  前端画完才要下一帧（pacing=ack）
      <--input_mouse/input_keyboard-- 校验 → ControlLease(必须持票) → MCP tools/call
      <--tabs(url)------------------ 导航成功后的页面地址（前端据此标 live）
      <--error(code,message)-------- 拒绝 / 失败（前端忽略，日志与抓包能看）
REST POST .../sandbox/browser-screenshot --> 同一缓存的一帧（轮询兜底）
```

每次连接的抓帧任务按 ≤2fps 往 `LatestFrame` 放；发送任务按自己的速度取。客户端
慢时槽里只留最新一帧（旧帧被覆盖，`skipped` 记账）——宁可丢中间帧，也不积压内存、
不让画面越跑越旧。连接结束时释放它持有的租约（不等 60 秒超时），但**不清缓存**
（REST 兜底与下一个观众还能用最近一帧）。

票据 vs 租约是两条轴：票据回答"能不能看这个工作区的浏览器"（观看永远只读），
`ControlLease` 回答"这个人现在能不能动页面"。JS 不能给 WebSocket 设
`Authorization` 头，所以票据走 URL，且**只授权观看**。

## 8. 验收清单

- [x] `browser.rs`：`BrowserRuntime` trait（view / control / navigate / screenshot）+
      假实现（四个方法成功与 `Unavailable`）；
- [x] 三条路由：成功形状、501 `browser_unavailable`、404 归属、400
      `browser_egress_denied`、409 `browser_held_by_human`；
- [x] `BrowserView` 的 JSON 与前端 `BrowserViewAnswer` 逐字段一致（`running` 才带 `url`）；
- [x] `ControlLease`：take / renew / release / 冲突（人 vs agent）/ 60s 超时 /
      10 分钟空闲清理；
- [x] MCP 注册：有端点 + 开关 → `direct_catalog` 出现 `browser` server；
      没端点 / 开关关着 → 不出现；
- [x] `features.browser` 仍为 `false`（打开方式见 §5.1）；
- [x] 出口黑名单（p1 的用例继续跑）；
- [x] `apps/server/tests/api_browser.rs`：三条路由的契约测试（状态码 + 响应体 +
      错误码，离网 / 假运行时）；

**browser-p3：**

- [x] `browser_frames.rs`：PNG/JPEG 尺寸解析、每工作区缓存、并发抓帧只抓一次、
      `LatestFrame` 的 latest-wins；
- [x] `browser_stream.rs`：票据 round-trip / 篡改 / 过期 / 用途隔离、`maxFps` 钳到
      ≤2、下行消息与前端 `readStreamMessage` 逐字段一致；
- [x] `browser_input.rs`：前端与归一两种形状、坐标/长度/枚举校验、键位与修饰键映射、
      固定窗口限流；
- [x] `browser_egress.rs`：真实 TCP 代理拒绝 metadata / 私网 / 非白名单回环端口、
      解析后再判、绝对形式转发、隧道转发、审计有界；
- [x] `browser_snapshot.rs`：同步后绑定为 `direct`、失败 60 秒负缓存；
- [x] `mcp_direct`：同步之后 `browser__*` 真的出现在 direct 面；
- [x] `apps/server/tests/api_browser_stream.rs`：WS 握手 + 帧形状 + ack、
      租约拒绝 / 别人持票 / 交还、坏票据 401、截图缓存复用与 idle、
      断开释放租约；
- [x] `back` / `forward` / `reload`（方案 A，§7.2）；
- [ ] daytona preview relay（#85，§9）；noVNC 直连（§7.3，明确不做及原因）。

## 9. Daytona 浏览器 preview relay（issue #85）

**状态：未实测。** 本环境没有 Daytona API key、也没有可创建的真实沙箱；本 PR
只交付可复跑的验证脚本与离线能确认的事实，不伪造日志/结论。

可复跑脚本：`scripts/verify-daytona-browser-preview.sh`（创建沙箱 → 沙箱内起
Playwright MCP + relay → 沙箱内 initialize/tools/list → 可选经 preview URL 从
控制面主机再握手 → 输出 Markdown 报告到 `/tmp/daytona-browser-preview-report.md`）。

### 离线可确认的事实

| 事实 | 出处 |
|---|---|
| Playwright MCP 只绑容器回环 `127.0.0.1:8931` | `assets/browser/entrypoint.sh`（`--host 127.0.0.1`） |
| relay 是 `socat 0.0.0.0:8932 → 127.0.0.1:8931`，**没有鉴权** | `entrypoint.sh` 的 `BROWSER_MCP_RELAY=1` |
| 控制面只接受**回环**的 `ROOSTBOT_BROWSER_MCP_URL`，非回环直接报错 | `crates/roostbot-api/src/browser_mcp.rs` |
| Daytona provider 没有 PreviewProvider；`preview()` 返回 `None` → HTTP 501 | `crates/roostbot-sandbox/src/daytona.rs` |

### 由此推出的方案边界（待实测确认）

1. **控制面侧隧道（推荐先试）**：运维把 Daytona 为 8932 签发的 preview URL
   通过 `ssh -L` / socat 映射到控制面 `127.0.0.1:<port>`，再把
   `ROOSTBOT_BROWSER_MCP_URL` 指向该回环地址。鉴权由 preview token 负责；
   控制面不需要认识 preview 协议。
2. **原生 signed preview 客户端**：让 `BrowserMcpConfig` 接受带 token 的
   preview URL（新增 token 注入、TLS 校验、出口策略），属于新能力，不在本 issue。
3. **不可行时的替代**：保留现有 MCP screenshot / WS 帧路径（`browser_frames.rs`），
   浏览器仍跑在沙箱里；只要控制面能通过回环隧道拨到 MCP 即可，不需要把 relay
   端口直接暴露给用户。

### 实测时需要记录（脚本已覆盖）

- 沙箱内 `initialize` / `tools/list` 是否成功（原始响应头 + body）；
- 从控制面主机经 preview URL `initialize` 的 HTTP 状态与 RTT；
- `tools/call` 的 `browser_take_screenshot` 是否返回非空 PNG；
- 若做 WS 帧流：跨沙箱是否可达、握手耗时/丢帧。

判定：以上任意一步失败，就按「仅截图」降级，不把 relay 端口方案视为通过。

# 浏览器能力：沙箱 Chrome + Playwright MCP

> 迁移自 dsalpha `src/ptc_agent/core/sandbox/browser_runtime/`（`proxy.py` 出口限制、
> `protocol.py` 常量、`gate.py` 接管闸、`hold.py` 持有租约）与
> `plugins/alternative_data/skills/browser/SKILL.md` 的 agent 用法约定。
>
> **browser-p1** 落了基础件：镜像配方、出口黑名单（判定）、能力开关、
> MCP 端点配置解析。
> **browser-p2（本批）** 落了运行时 trait + 假实现、3 条 HTTP 路由、
> `ControlLease`（浏览器侧）、以及把端点注册进线程 MCP 工具面的判定。
> **仍未做**：WS 帧流与输入回传、`tools/list` 快照同步、真正的出口代理强制、
> `back/forward/reload`。见 §7。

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
                    │        │ 出口：--proxy-server（下一批）               │  │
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
| 出口策略 | `crates/roostbot-api/src/browser_policy.rs` | 地址 → 允许/拒绝（含稳定理由）；p2 由 `browser-navigate` 调用 | ✅ 判定（强制仍缺，见 §7） |
| 能力开关 | `routes/features.rs` 的 `browser` | 前端入口 + MCP 注册；**与路由是否存在无关** | ✅ p2（仍为 false，见 §5.1） |
| 3 条 HTTP 路由 | `crates/roostbot-api/src/routes/browser.rs` | 观看 / 接管 / 导航（形状照前端 `sandbox.ts`） | ✅ p2 |
| 接管租约 | `crates/roostbot-api/src/browser_lease.rs` | `ControlLease`：人 / agent 谁在动页面 | ✅ p2（浏览器侧） |
| 观看 | 前端 `BrowserViewer` | 截图 / WS 帧流 | **未做**：本批 `browser-view` 只回答 `idle` / `unavailable` |
| MCP 工具清单 | 快照（`mcp_tool_snapshots`） | 注册了 server 行，但 `tools/list` 的浏览器同步在下一批 | **未做** |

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
| `POST /api/v1/workspaces/{id}/sandbox/browser-view` | `{start?}`（没 body 也行） | `{state}` 或 `{state:"running", url}` | `start:true` 才允许顺手把浏览器拉起来；真实现本批不返回 `running`（没有帧流，不编 URL） |
| `POST .../sandbox/browser-control` | `{holder, action: take\|renew\|release, releases?}` | `{held}` | `take` 会把浏览器拉起来再拿租约；`release` 恒回 `held:false`；`releases` 只接住（输入回传下一批） |
| `POST .../sandbox/browser-navigate` | `{holder?, action: open\|back\|forward\|reload, url?}` | `{done, reason?}` | `reason ∈ not_held\|not_running\|bad_address\|failed`；缺 `action` 按 `open` 处理（兼容只传 `{url}` 的调用） |

错误码（稳定、机器可读）：

| 状态 | `detail.code` | 何时 |
|---|---|---|
| 404 | —（`{message}`） | 工作区不存在 / 不属于当前用户（不泄露存在性） |
| 400 | `browser_bad_address` | 地址解析不了、scheme 不是 http/https、带凭据、缺 host/port |
| 400 | `browser_egress_denied` | 过 `browser_policy::check_browser_egress` 被拒（`detail.reason` 是稳定理由，如 `cloud_metadata` / `private_network` / `service_port`） |
| 400 | `browser_invalid_action` / `browser_invalid_holder` | 未知 action / 空 holder |
| 400 | `browser_action_unsupported` | `back`/`forward`/`reload`：运行时 trait 本批只有 `navigate(url)`，不假装做过 |
| 409 | `browser_held_by_human` | 人持有页面时 **agent** 的导航（请求不带 `holder`）；什么都不做 |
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
`[::1]`、带尾点的 `metadata.google.internal.` 都成立。**本批只做判定**：
真正的拦截要等 §7 的 `--proxy-server` 与解析后再判（名字可以解析到被拒的地址，
这正是 dsalpha 用代理而不是 Chrome blocklist 的原因）。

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

已有缺口（下一批补）：注册的是 **server 行**（"去哪儿拨"），工具的 `tools/list`
快照还没有浏览器同步入口，所以 direct 面此刻还列不出 `browser__*` 工具。接快照
之后调用路径不变（`mcp_direct` 的 `RpcSession`）。

## 6. 端口方案

| 端口 | 谁监听 | 绑定 | 暴露方式 |
|---|---|---|---|
| 8931 | Playwright MCP | 容器内 `127.0.0.1` | 不直接暴露；`BROWSER_MCP_URL` 指向 relay 或 preview |
| 8932 | relay（可选，`BROWSER_MCP_RELAY=1`） | 容器内 `0.0.0.0` | docker `-p 127.0.0.1:18931:8932`；daytona preview |
| 18931 | 宿主侧映射 | 宿主 `127.0.0.1` | 同机控制面直连 |
| 9225 | 出口代理（下一批） | 容器内 `127.0.0.1` | 不暴露，Chrome 用 `--proxy-server` 指过来 |

`--output-dir /workspace/.agents/browser`：截图与下载落**工作区**里，agent 用文件
工具就能读到（`.agents/` 是既有约定），不需要第二条取图通道。

## 7. 下一批（browser-p3）

按依赖顺序，**前两项是"能看、能操作"的最小闭环**：

1. **帧流 + 输入回传**（`/ws/v1/workspaces/{id}/browser`）：JPEG 帧按 `pacing`/`maxFps`
   推送；鼠标/键盘事件走同一条 WS 回传（前端 `browserStream.ts` 已就绪，协议见
   `browserProtocol.ts`）。这一步会改 `BrowserRuntime::view` 的返回值：从
   `Unavailable` 变成 `Running { url }`（短时签名地址，只在内存里）。`browser-control`
   的 `releases` 届时真正消费。
2. **`tools/list` 快照同步**：注册的 `browser` server 行还缺工具清单。加一个
   "浏览器端点 → 快照"的同步（复用 `mcp_discovery` 的 `initialize` + `tools/list`），
   direct 面才会出现 `browser__*` 工具；快照仍是唯一工具清单来源（不绕开 T1）。
3. **真正的网络强制**：`browser_policy` 现在只是判定表。要真正拦住：
   （a）沙箱里跑出口代理、Chrome 以 `--proxy-server` 指向它；
   （b）代理**解析后**按地址判（一个名字解析出多个地址，任一被拒就整名拒绝），
   而不是按 URL 文本判。
4. **`back` / `forward` / `reload`**：需要 `browser_navigate_back` /
   `browser_press_key` 一类 MCP 工具；运行时 trait 扩一个 `press` 或把动作做成枚举。
   本批明确 400 `browser_action_unsupported`，不假装做过。
5. **桌面接管的实现**：`ControlLease` 目前只有浏览器侧。桌面接管（
   `POST /computers/{id}/desktop/takeover`）已有自己的会话表；合并时按 §3.1 的
   同一张表对齐（桌面独占总能压过浏览器）。
6. **daytona preview relay**：v1 的 `ROOSTBOT_BROWSER_MCP_URL` 只收回环；跨机部署
   要签发的短期 URL + token relay。
7. **截图轮询兜底**：没有 WS 的客户端（或 WS 首帧超时）走 `browser-take-screenshot`
   之类的最小接口；运行时 `screenshot()` 已经在（本批只有测试覆盖）。

## 8. 验收清单（browser-p2）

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
- [ ] 帧流 / 输入回传 / 快照同步 / 代理强制 / back-forward-reload —— p3。

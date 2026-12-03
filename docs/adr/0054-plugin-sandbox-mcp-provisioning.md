# ADR 0054：插件安装即沙箱落地（MCP runtime provisioning）

- 状态：**已采纳**
- 日期：2026-12-04
- 关联：[`0039-plugin-installer-p2`](0039-plugin-installer-p2.md)、
  [`0042-mcp-placement`](0042-mcp-placement.md)、
  [`0049-plugin-forge-source-urls`](0049-plugin-forge-source-urls.md)、
  [`docs/contracts/plugins.md`](../contracts/plugins.md)、
  [`docs/contracts/mcp.md`](../contracts/mcp.md) §1

## 背景

契约（`docs/contracts/mcp.md` §1）早就写明 **MCP server 本质跑在用户的沙箱里**，
控制面不 spawn 任何 MCP 进程。但插件安装链路此前只做一件事：把 `mcpServers`
条目 fan-out 成 `mcp_servers` 行（`plugin_fanout.rs`），**写完库就结束**。

结果是一个"声明了但没人装"的空洞：

1. stdio 行带 `placement=sandbox`，但沙箱里既没有那个二进制，也没有任何代码去
   装它；`discover` 要等用户手点，而且第一次就会因为缺依赖失败。
2. `placement=sandbox` 没有快照 ⇒ PTC overlay 生成的 wrapper 里**一个函数都没有**。
3. 内置包（如 `quant-mcp`）里 7 个 HTTP 服务反而被注册成**控制面 host preset**，
   要求在控制面机器上设 `ROOSTBOT_*_MCP_URL` 指向外部服务——与契约相反。
4. 上传 / git 来源的插件包**无法自带 server 代码**：`plugins_package` 只保留
   `plugin.json` / `mcp.json` / `README.md` / `skills/` / `agents/`，其余文件被丢弃。

一句话：**执行路径已经通了（沙箱内 `mcp_client.py` 支持 stdio + http），
安装路径根本不存在。**

## 决定

插件的 `mcp.json` 条目长出一个可选的 `sandbox` 安装块；插件安装（上传 /
URL-git / 内置包）**在装完 DB 之后，立刻把这台 server 装进该用户的沙箱**，
并在沙箱里做一次真实 `tools/list` 写快照。

### 1. 清单面（`mcp.json`，宽容 schema，全部可选）

```jsonc
{
  "mcpServers": {
    "news": {
      "type": "http",
      "url": "http://127.0.0.1:50059/mcp",
      "placement": "sandbox",            // host | sandbox；缺省按 transport 规则
      "sandbox": {
        "source": {                      // 可选：上游仓库摊进沙箱
          "git": "https://github.com/JingxuanC/news-mcp",
          "rev": "main"                  // 缺省 HEAD；也接受 commit SHA
        },
        "install": [                     // 顺序执行；非 0 退出即该 server 失败
          ["python3", "-m", "venv", "${SERVER_ROOT}/.venv"],
          ["${SERVER_ROOT}/.venv/bin/pip", "install", "-r",
           "${SERVER_ROOT}/requirements.txt"]
        ],
        "start": [                       // 常驻进程；幂等（pidfile 活着就不重启）
          ["${SERVER_ROOT}/.venv/bin/python", "-m", "news_mcp", "--port", "50059"]
        ],
        "health": { "tcp": "127.0.0.1:50059", "timeout_s": 120, "interval_s": 2 },
        "env": { "PYTHONUNBUFFERED": "1" }
      }
    }
  }
}
```

- 命令是 **argv 数组**，不经 shell（与 `POST …/sandbox/packages` 的既有姿态一致）。
  需要 shell 语义时自己写 `["sh", "-lc", "..."]`，由包作者承担。
- `install` / `start` 缺失 ⇒ 该 server 只是"声明"，安装器不去动它（向后兼容）。
- `${PLUGIN_ROOT}` / `${PLUGIN_DATA}` / `${SERVER_ROOT}` 三个变量只在沙箱侧展开：
  - `${PLUGIN_ROOT}` = `<ws>/.roostbot/plugins/<plugin>/root`（暂存的插件包树）
  - `${PLUGIN_DATA}` = `<ws>/.roostbot/plugins/<plugin>/data`（跨版本保留）
  - `${SERVER_ROOT}` = 有 `source.git` 时 `${PLUGIN_DATA}/servers/<key>`，
    否则 `${PLUGIN_ROOT}`
- `health.tcp` / `health.http` 二选一；`timeout_s` 缺省 120、`interval_s` 缺省 2，
  上限 900 / 30。

### 2. 执行面

安装器只用 [`ExecServer`]（`exec` / `read_file` / `write_file`），因此
local / docker / daytona 走同一条代码路径：

| 步骤 | 动作 | 幂等键 |
|---|---|---|
| stage | 把插件包树写进 `${PLUGIN_ROOT}`（远端走 `write_file`，本地直写） | `content_hash` |
| source | `git clone --depth 1 [--branch rev]` / 已存在则 `fetch` + `reset --hard` | HEAD sha |
| install | 顺序执行 `install` argv，单条 600 s、整包 1800 s **绝对截止时间**（每条命令前重算余量） | `.provisioned` 里的 `content_hash` |
| start | 每条 `start` 命令一个 `setsid` 进程：pidfile `${PLUGIN_DATA}/run/<key>.<n>.pid`，日志 `${PLUGIN_DATA}/logs/<key>.<n>.log`；起完等 1.5 s 再确认子进程没退出 | pidfile 存活；`force` 时先按进程组停旧的再起 |
| health | 轮询 tcp / http，直到 `timeout_s` | — |
| discover | 沙箱内 `python3` 载入 `.agents/tools/mcp_client.py`，对该 server 跑一次 `tools/list` | 发现缓存指纹（ADR 0042） |

发现**统一走沙箱内客户端**（stdio 与 http 同一代码路径），因为那正是回合里真正
被调用时用的客户端；控制面直连 http 会给出"控制面能连、沙箱连不上"的假成功。

`.provisioned` 是 `${PLUGIN_ROOT}/.provisioned`（JSON，记 `content_hash` 与每个
server 的终态）。指纹没变且没有 `force` ⇒ 整个流程短路，安装/重跑接近零成本
（与 `mcp_overlay` 的 generation 指纹同一套心智模型）。

三条与"进程"有关的硬规则，都是踩过才写下的：

1. **`force`（更新、显式重跑）= 重启**。旧进程跑的是上一版的参数与目录，而
   `stage` 已经把 `${PLUGIN_ROOT}` 换成新内容；不复用 pidfile 存活判据，会出现
   "报告写新指纹、实际跑旧进程，健康检查还照样过"。
2. **启动要复核**。启动脚本是 fork 完就返回，`$!` 在子进程已经死了之后照样写得进
   pidfile——入口不存在时若不复核就会报 `installed`，而工具面里什么都没有。
3. **清单里没有的 server 要被回收**。更新删掉一台时，`stage` 不会碰
   `${PLUGIN_DATA}`（要保住用户的 venv），旧进程会一直占着端口而库里已不指向它。
   落地前按 `run/*.pid` 与本次 key 集合比对，多的按进程组停掉。

卸载方向相反：**先提交状态，再动不可逆的东西**。`delete_fan_out` + `delete_plugin`
成功之后才拆沙箱目录——不然一次存储抖动会留下"插件还在列表里、数据已经没了"。

### 3. 数据面

- 插件包树在控制面留一份：`<data_dir>/plugin-packages/<user_id>/<plugin>/sha256%3a<hex>/`。
  沙箱被重建（docker recreate / 镜像换代）后靠它重新 stage，不必让用户重装。
  目录名是**转义后**的指纹：`content_hash` 里带 `:`，路径段必须把
  `[A-Za-z0-9._-]` 之外的字节 `%XX` 转义，否则 `a:b` 与 `a-b` 会落进同一棵树。
  插件名不动（数据库约束 `^[a-z0-9-]{1,64}$`，转义是恒等）。
- `plugins.package_manifest jsonb`：`[{path,size,sha256}]`，只存清单不存字节。
- `plugins.provisioning jsonb`：最近一次落地的报告（见 §4）。
- 删除插件时删这两份 + 沙箱内 `${PLUGIN_ROOT}` 与 pidfile 对应的进程（尽力而为）。

### 4. 报告与 API

安装响应（`POST /api/v1/plugins`、`/upload`、`/bundled/{pack}/install`）的
`report` 保留既有组件语义，新增 `report.provisioning`（与 `plugins.provisioning`
同一份结构，见下）。落地**不参与安装事务**：失败只进报告与 `diagnostics`，
绝不回滚一次装成功的插件。

两级终态，别混：

- 整体 `report.provisioning.status`：`installed | partial | failed | sandbox_unavailable`
  （`partial` = 至少一台没成，其余可能在跑）；
- 逐台 `report.provisioning.servers[<name>].status`：
  `installed | skipped | failed | blocked_secrets | timeout`
  （`skipped` = 条目没有 `sandbox` 块，安装器不碰；
  `blocked_secrets` = `sandbox.env` 引用的 vault 键没有值；
  `timeout` = 1800 s 总预算用完，可重跑）。

`POST /api/v1/plugins/{name}/provision` 显式重跑（body `{force?: bool}`，可省）：
- `200` → `{plugin, provisioning}`；
- `404 plugin_not_found`；
- `409 sandbox_unavailable`（这个部署没有执行面，或机器起不来）；
- `400 plugin_has_no_sandbox_servers`（这个插件的条目都不带 `sandbox` 块）；
- `400 plugin_package_unavailable`（控制面没有这份包树的留档，只能重装）。

`GET /api/v1/plugins/{name}` 与 `GET /api/v1/plugins` 都增加 `provisioning`
字段（`null` = 从没做过：没装过、机制上线前装的、或这个插件没有沙箱条目）。

### 5. 安全

- 命令**只在用户自己的沙箱里**执行；控制面永不 `Command::new` 上传包里的东西
  （ADR 0039 的边界保持）。沙箱是这台机器上用户自己的隔离边界，与
  `POST …/sandbox/packages` 同一威胁模型。
- 部署级 kill-switch：`ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off` ⇒ 安装只写库不落地
  （报告如实写 `sandbox_unavailable`）。
- 权限：安装/重跑要求 principal 是该插件 owner（`plugins.user_id`），与既有路由一致。
- 秘密：`install` / `start` 的 `env` 里写的是 `env_refs` 名单（值走 vault），
  控制面只把**解析后的值**注入沙箱进程环境，不落库、不进报告、不进日志。
- 日志尾部（每 server 末尾 4 KiB）落进 `provisioning`，供 UI 排错。脱敏用**实际
  解析出来的 secret 值**（≥6 字符）替换成 `[secret]`，而且**先脱敏再截断**：反过来
  的话，被切在边界上的半截密钥会原样留下。
- 报告里的 `source` 是**抹掉 userinfo 的** git URL（`https://***@host/repo`）：
  私有源常把 token 写在 URL 里，而报告会落库、会进 API 响应。
- `placement: "sandbox"` 的 HTTP 条目**不在安装期做控制面探活**：它声明的回环是
  沙箱里的回环，控制面去探 `127.0.0.1:<port>` 等于问宿主机上同端口的陌生服务
  （还可能把用户凭据发给它）。这类条目在 `report.probes` 里记 `skipped`，握手在
  沙箱里做（`health` + 发现）。所以 `mcp_handshake_failed` 永远不会因为 sandbox
  条目出现。
- 打开方式：沙箱执行面本身要可用。`local` provider 默认禁用（没有隔离），自托管 /
  开发机需要 `ROOSTBOT_ALLOW_LOCAL_EXEC=1`；docker / daytona 走各自的 provider。
  执行面不可用时报告是 `sandbox_unavailable`，不是假装装好了。

### 6. 明确的非目标（v1 不做）

- **typed（direct）工具面**：`placement=sandbox` 仍不进 `mcp_direct`，工具经 PTC
  wrapper（`execute_code` 里的 `import tools.<server>`）触达。把 sidecar 扩成
  "任意 DB 行 → typed 工具"是下一批。
- **sse**：沙箱内客户端只实现 stdio + http；`sse` 条目仍按 host 语义解析。
- **git 更新**：`POST /{name}/update` 的 URL 重取仍是 501（ADR 0039 维持）。
- **端口分配 / 冲突仲裁**：端口由包作者在清单里写死，安装器只做探活；同一沙箱
  两个包抢同一端口表现为后启动者 health 失败。
- **E2b / Ssh**：`mcp_overlay::target_for` 对这两类返回 `None`，安装器同样跳过。
- **跨工作区可见性**：插件落的 MCP 行在用户的 **home** 工作区，而 overlay 与
  执行面都是按 `workspace_id` 取的（issue #255 的既有作用域），所以在其它工作区
  里的回合看不到这些 server。v1 不动这条规则：把插件行"广播"到每个工作区是另一
  个决定（要连 `mcp_servers` 的唯一键与禁用语义一起改）。

## 代价

- 安装从"纯 DB 写"变成"可能跑几分钟的命令"，路由的超时与 UI 等待都要重新设计
  （v1：安装请求内联执行，`install` argv 预算 1800 s；超时的话返回
  `provisioning.status="timeout"`，用户可以再点重跑）。
- 引入"插件能在用户沙箱里执行命令"这一条新的信任面：上传包是**用户自己**装的，
  但市场里别人的包也走同一条路。v1 靠"只在用户自己的沙箱执行 + 报告透明 +
  kill-switch"控制；要更严就得加安装前确认弹窗（前端）。
- 沙箱内多了一份包树与 venv，磁盘占用从 MB 级变成几百 MB 级（qlib / 模型权重这
  类包尤其明显），需要后续的容量核算与清理策略。
- `plugins_package` 不再丢弃未知文件，解包体积上限（`MAX_UNPACKED_BYTES`）会更快
  被顶到。

## 何时重估

- 需要 typed 工具时：sidecar 改成吃 DB 行，typed 与 PTC 共用同一份快照。
- 需要"安装不阻塞请求"时：把 provisioning 改成后台任务 + 事件流（复用 `runs`）。
- 需要给第三方包加安装确认时：在 `POST /plugins` 加 `confirm_sandbox_install` 字段，
  并让前端展示 `install` argv 与 `source.git`。
- 沙箱内需要长驻会话时：`SessionProvider` 目前在 Daytona 才有实现，Docker 补齐后
  `start` 可以不用 `setsid` 而是真会话。

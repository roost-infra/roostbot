# 插件 / 市场 / 页面插件 / 内容台 / 计费转发（批次 12b + 12c）

> 范围：16 条路由（plugins 10、marketplace 1、page-plugins 2、content-desk 2、billing 1）。
> 迁移 [`0018_plugins.sql`](../../crates/roostbot-db/migrations/0018_plugins.sql) +
> [`0023_plugin_provenance.sql`](../../crates/roostbot-db/migrations/0023_plugin_provenance.sql) +
> [`0062_plugin_installer_p2.sql`](../../crates/roostbot-db/migrations/0062_plugin_installer_p2.sql)。
> 行为以本文为准；ADR [`0016`](../adr/0016-plugin-fan-out.md) 记录"插件是分发包装"的决策。
> P2 安装器（issue #255，ADR [`0039`](../adr/0039-plugin-installer-p2.md)）的组件种类、
> `renamed` 字段与 `plugin_secrets_required` / `mcp_handshake_failed` 两个 422 见 §1 / §3；
> URL 安装入口（400 `invalid_source_url` / 502 `fetch_failed`）见 §3.1。
> 其余 12b 路由（微信 / OAuth / 连接应用 / 日历）仍属于兄弟批次。

---

## 1. 插件包格式（zip / tar.gz）

```text
plugin.json              必填
mcp.json                 可选，{"mcpServers": {name: {type, command, args, env, placement?, sandbox?} | {type, url, headers, placement?, sandbox?}}}
skills/<name>/SKILL.md   可选，可多个（一个目录一个技能）
agents/<name>.md         可选，可多个（一个文件一个 subagent；P2）
README.md                可选
```

`mcp.json` 是 **closed schema**（未知字段 422）：条目只认 `type` / `transport` /
`command` / `args` / `env` / `url` / `headers` / `description` / `placement` /
`sandbox`，多一个键就拒。ADR 0054（0096）把 `placement` 与 `sandbox` 加进了白名单，
但**只校验结构**——`placement` 必须是字符串、`sandbox` 必须是对象；`sandbox` 里面的
语义归安装器（`plugin_sandbox::ServerSandboxSpec`），包校验层不解释它。字段含义见
`assets/mcp/README.md` §9 与本文 §3.3。

`plugin.json`（**宽容 schema**：未知顶层字段容忍并原样保留）：

```jsonc
{
  "name": "market-brief",     // 必填，^[a-z0-9-]{1,64}$
  "version": "1.2.0",         // 必填，1–64 位字母/数字/.+-
  "description": "每日行情简报", // 可选，≤ 2000 字符
  "author": "…",              // 可选
  "license": "MIT",           // 可选
  "keywords": ["行情"],        // 可选，字符串数组
  "secrets": [                 // 可选，凭据声明（P2，closed schema）：安装前必须可解析
    {"name": "GITHUB_TOKEN", "label": "GitHub", "description": "只读 token",
     "docs_url": "https://…", "regex": "^ghp_"}   // label/description/docs_url/regex 可选
  ]
}
```

校验顺序：归档可读 → 定位唯一的 `plugin.json`（`subdir` 先选子树）→ 清单必填字段。
失败一律 **422**，`detail` 是对象：

```jsonc
{"detail": {"code": "invalid_plugin_manifest", "field": "name", "reason": "必填"}}
{"detail": {"code": "invalid_archive", "reason": "zip 打不开: …"}}
{"detail": {"code": "multiple_plugins", "candidates": [".", "plugins/two"],
            "hint": "用 subdir 选中其中一个插件目录再上传"}}
{"detail": {"code": "plugin_secrets_required",
            "secrets": [{"name": "GITHUB_TOKEN", "label": "GitHub",
                         "description": "", "docs_url": null, "regex": null}]}}
{"detail": {"code": "mcp_handshake_failed",
            "component": "github", "reason": "HTTP 探活失败（initialize 未成功）"}}
```

- `plugin_secrets_required`：`plugin.json.secrets[]` 声明在用户级 vault 与本次上传的
  `secrets` 里都解析不到。`detail.secrets` 原样回带未解析的声明（`name` 必填，
  `label` / `description` / `docs_url` / `regex` 可选；未声明时为 `""` / `null`），
  客户端据此弹凭据表单再带着值重试（前端 `pluginSecretsRequired`，
  `apps/web/src/pages/ChatAgent/utils/api/plugins.ts:153`）；
- `mcp_handshake_failed`：安装前的 MCP 探活失败，**整包不装**；`detail.component`
  是 `mcpServers` 的 key，`detail.reason` 是失败原因（URL 非法 / 回环探活失败等，
  上游细节只进服务端日志）。只有**真正执行了探测且失败**才返回该错误：stdio
  一律不在安装期执行，非回环 HTTP 不探活，**`placement: "sandbox"` 或带 `sandbox`
  块的条目更不探**（它在沙箱里的回环，控制面探等于去问宿主上同端口别的服务）
  ——这些都在 `report.probes` 里记 `skipped`，握手推迟到沙箱里由安装器做
  （§3.3）。**所以 sandbox 条目永远不会触发这个 422。**
- multipart 上传包 ≤ **8 MiB**（`MAX_PACKAGE_BYTES`）；URL 下载 ≤ **64 MiB**
  （`MAX_SOURCE_PACKAGE_BYTES`）→ 超限都是 **413 `upload_too_large`**；
- 解包总量 ≤ 64 MiB、文件数 ≤ 2000（防 zip bomb）；路径逃逸（`..`）直接 422；
- 没建模的顶层条目（LICENSE / 扩展目录）报 `info` 诊断，不阻断安装；
- 技能内容约定：`SKILL.md` 是正文，同目录其它文本文件按路径排序后用
  `<!-- file: <相对路径> -->` 分隔拼进同一条 `content`；二进制文件跳过并记 warning。

---

## 2. Fan-out（核心）

插件**不是第四层配置**。装好之后：

| 包里的东西 | 落到哪 | provenance |
|---|---|---|
| `skills/<name>/` | `skills` 表一行（用户级） | `skills.source_plugin = <插件名>` |
| `mcpServers.<key>` | `mcp_servers` 表一行（用户 home 工作区） | `mcp_servers.source_plugin = <插件名>` |
| `agents/<name>.md` | `plugin_subagents` 表一行（用户级，P2） | `plugin_subagents.source_plugin = <插件名>` |

`mcpServers.<key>` 若带 `sandbox` 块，写行之后还要**在这个用户的沙箱里落地**
（拉源码 / 装依赖 / 起进程 / 探活 / 发现），见 §3.3。落地的成败不改行的存在性：
行照写，`placement` 按清单写 `sandbox`，装失败了在 `provisioning` 里如实报。

agent 侧只看见技能、MCP server 与 subagent：`.agents/skills` 投影读 `skills`，
MCP 消费者读 `mcp_servers`，subagent 运行时读 `plugin_subagents`——**没有任何
`plugin__` 工具前缀**。

- 技能名：1–80 字符，只允许字母 / 数字 / `.` `-` `_`（与 `/api/v1/skills` 同一规则）；
- MCP server 名：`^[a-z0-9][a-z0-9_-]{0,63}$`；
- subagent 名：`agents/<name>.md` 的文件名 / frontmatter `name` 先归一成小写
  `[a-z0-9_-]`（其它字符折成 `-`，截断 64），归一结果须匹配
  `^[a-z0-9_-]{1,64}$`；归一后与原文不同 → 组件 `renamed=true`（见 §3）；
- `env` / `headers` 只保存**键名**（`env_refs` / `header_refs`），值绝不落库；
  P2 起显式 `{"secret": "NAME"}` / `{"$secret": "NAME"}` 绑定只支持**同名**
  （ref 名就是 vault 名：`{"secret": "KEY"}` 的 KEY 必须等于 env 变量名 /
  header 名），跨名绑定在条目级明确拒绝（该条 `invalid`，reason 指向
  「ref 名就是 vault 名」），不做静默错绑；内联明文仍只提示、不落库；引用的
  凭据既不在 vault 也未在 `plugin.json.secrets[]` 声明时，报告带
  `secrets_not_bound` warning 并跳过该条握手；
- 同名技能 / MCP server / subagent 已存在（用户自己建的或别的插件占着）→ 该组件
  `exists`，**不覆盖**；整个插件重复安装 → **409 `plugin_exists`**；
- 组件级失败不拖垮整包：非法技能名 / 非法 subagent 名 / subagent 正文为空 /
  单条 MCP 配置坏 → 201 + `invalid` 状态。

---

## 3. 插件（11 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/plugins` | 列表（`?limit=`，默认 50 / 上限 200） |
| `POST` | `/api/v1/plugins` | `{source_url}` 远程安装（https；forge repo/tree URL 或直接归档，≤ 64 MiB）→ 201 + `Content-Location` + `{plugin, report}` |
| `POST` | `/api/v1/plugins/upload` | **multipart**（`file` + 可选 `subdir`），201 |
| `POST` | `/api/v1/plugins/bundled/{pack}/install` | 安装内置包（`assets/plugins/<pack>` + `assets/mcp/<pack>.json`，不走网络）→ 201 |
| `GET` | `/api/v1/plugins/{name}` | 单个（含组件状态） |
| `DELETE` | `/api/v1/plugins/{name}` | 卸载：删三类 fan-out 行 + 插件行，204 |
| `PATCH` | `/api/v1/plugins/{name}/enabled` | 插件级启停（不删行） |
| `POST` | `/api/v1/plugins/{name}/provision` | **重装 MCP 进用户沙箱**（ADR 0054）；`{force?: bool}` → 200 `{plugin, provisioning}` |
| `GET` | `/api/v1/plugins/{name}/export` | 重新打成 zip（可再次上传） |
| `POST` | `/api/v1/plugins/{name}/update` | 远程更新：v1 **501 `source_url_unsupported`** |
| `POST` | `/api/v1/plugins/{name}/update/upload` | multipart 替换（先删旧 fan-out） |
| `POST` | `/api/v1/plugins/{name}/sse-upgrades` | **501 `upgrade_stream_unsupported`**（MCP 细节，归 mcpp 批次） |

视图：

```jsonc
// GET /api/v1/plugins
{"plugins": [ /* PluginView */ ], "next_cursor": null}

// PluginView
{
  "name": "market-brief",
  "version": "1.2.0",
  "description": "每日行情简报",
  "author": "Roost", "license": "MIT", "keywords": ["行情"],
  "enabled": true,
  "readme_excerpt": "…",                 // README 前 2000 字符
  "components": [
    {"kind": "skill", "key": "review", "name": "review", "status": "enabled",
     "enabled": true, "source_plugin": "market-brief"},
    {"kind": "mcp", "key": "github", "name": "github", "status": "enabled",
     "enabled": true, "source_plugin": "market-brief"},
    {"kind": "subagent", "key": "reviewer", "name": "reviewer", "status": "enabled",
     "enabled": true, "source_plugin": "market-brief"}
  ],
  "content_hash": "sha256:…",            // 整包规范化指纹；0062 前旧行为 ""
  "provisioning": { /* ProvisionReport */ }, // ADR 0054；没装过 / 不需要落地时为 null
  "installed_at": "…", "updated_at": "…"
}
```

`provisioning` 在 `GET /api/v1/plugins`（列表）与 `GET /api/v1/plugins/{name}`
（单个）里**都带**——列表里也带，页面刷新后才不用再点一次才知道装没装上。

- 插件是**用户级**：路径里没有工作区段；`plugins.workspace_id` 列预留（v1 恒 `null`）。
- `content_hash`：整包规范化 sha256（`sha256:<hex>`），更新时覆写，同版本改内容
  也能被看见；P2（0062）之前的旧行是空串 `""`。它不是并发令牌，只是内容指纹
  （ADR 0039）；前端 `PluginInfo` 没有对应字段（后端额外字段）。
- 上传 / 更新响应是 `{plugin: PluginView, report: InstallReport}`：

```jsonc
// 201 POST /plugins/upload；200 POST /plugins/{name}/update/upload
{
  "plugin": { /* PluginView */ },
  "report": {
    "components": [
      {"kind": "skill", "key": "review", "name": "review", "status": "created",
       "renamed": false, "reason": "", "warnings": []},
      {"kind": "mcp", "key": "Bad_Name", "name": "", "status": "invalid",
       "renamed": false, "reason": "MCP server 名必须匹配 …", "warnings": []},
      {"kind": "skill", "key": "taken", "name": "taken", "status": "exists",
       "renamed": false, "reason": "同名技能已存在，保持原样", "warnings": []},
      {"kind": "subagent", "key": "Reviewer.md", "name": "reviewer", "status": "created",
       "renamed": true, "reason": "", "warnings": []}
    ],
    "diagnostics": [
      {"level": "info", "scope": "plugin", "target": "LICENSE",
       "code": "unmodeled_file", "message": "…"}
    ],
    "servers_created": 0, "skills_created": 1, "subagents_created": 1,
    "probes": [
      {"component": "github", "transport": "http", "status": "passed", "reason": ""},
      {"component": "local", "transport": "stdio", "status": "skipped",
       "reason": "安装期不执行上传包指定的宿主程序（安全）；stdio 握手推迟到首次运行"}
    ],
    "provisioning": { /* ProvisionReport，见 §3.3；没有要落地的条目时为 null */ }
  }
}
```

- `kind` ∈ `skill` / `mcp` / `subagent`（P2 起；`subagent` 来自 `agents/<name>.md`，
  落到 `plugin_subagents`）；
- `renamed`：组件落库名与包内身份不同时为 `true`（subagent 的
  `Reviewer.md` / frontmatter `name: Reviewer` → `reviewer`）。该字段在 P2 之前的
  组件记录里不存在，反序列化按 `false` 处理（`#[serde(default)]`）；P2 起的
  安装响应**恒带**这个键。前端类型见
  `apps/web/src/pages/ChatAgent/utils/api/plugins.ts:38`（`PluginComponentResult`）；
- `status` ∈ `created` / `needs_secrets` / `exists` / `updated` / `invalid` /
  `skipped`。`needs_secrets` 只由内置包安装使用：组件行已落库，但引用的
  env / header 凭据还不在 vault（用户补齐后即可用）；它计入 `servers_created`，
  不是失败，也不会把整包拒绝；
- `report` 的其余字段：`diagnostics`；`servers_created` / `skills_created` /
  `subagents_created`（按 `status=created` 计数）；`secrets_created`（本次写进
  vault 的凭据名）；`secrets_required`（成功时为空，防御字段）；`dropped_files`
  （未建模的包内顶层条目）；
- `probes`：每个**可解析**的 `mcpServers` 条目的安装期探测结果——
  `component`（条目 key）/ `transport`（`stdio` / `sse` / `http`）/ `status`
  （`passed` / `skipped`）/ `reason`。`skipped` 表示**没有做握手**（stdio 一律
  不执行上传包指定的宿主程序；非回环 HTTP 不探活；`placement: "sandbox"` 或带
  `sandbox` 块的条目一律跳过——那是沙箱里的回环；引用的凭据不在 vault 也跳过），
  **不是通过**——真正的握手推迟到首次运行 / 沙箱落地（§3.3）。`mcp_handshake_failed`
  只在确实执行了探测且失败时返回（当前只有非沙箱的回环 HTTP）；解析失败的条目在
  `components` 里报 `invalid`，不进 `probes`；
- `PATCH …/enabled` 缺 `enabled` → 400 `invalid_enabled`；停用后技能**不在**
  `.agents/skills` 投影里、MCP server 与 subagent 不启用，但**行还在**；
- `update/upload` 的包名必须与路径名一致，否则 **409 `name_mismatch`**；
- 上游 `plugin.json` 的未知字段在 export 时原样回写（round-trip）。

### 3.1 URL 安装（`POST /api/v1/plugins`）

请求体只认 `{"source_url": "https://…/pack.zip"}`（其它字段忽略；请求体不是
合法 JSON → 400 `invalid_source_url`，`reason: "invalid_body"`）。

- 只认 `https`；URL 里不允许 username / password。预签名 URL 的 query 可以带，
  但写进 `plugins.source_ref` 时只保留 `scheme://host[:port]/path`
  （丢掉 query / fragment），避免把签名落库；
- 支持 forge URL（issue #312，归一化成站点 archive 端点后再下载）：
  - `https://github.com/{owner}/{repo}` / `…/tree/{ref}/{path}`；
  - `https://gitlab.com/{group}/{repo}/-/tree/{ref}/{path}`；
  - `https://codeberg.org/{owner}/{repo}/src/branch/{ref}/{path}`；
  - `https://bitbucket.org/{owner}/{repo}/src/{ref}/{path}`；
  - 裸 repo 用 `HEAD`（默认分支）；tree URL 的 `{path}` 作为 `subdir` 传给
    包校验，`#subdir=<path>` 片段可显式覆盖它（显式优先）；
  - 直接 `.zip` / `.tar.gz` / `.tgz` URL（含 forge release / archive 资源）
    原样下载；forge 上无法识别的路径（如 GitHub `blob` 页面）→ 400
    `invalid_source_url`，`reason: "unsupported_forge_path"`，不再把 HTML
    当归档；
- 下载成功后与 multipart 上传走**完全同一条**校验 + 安装管线：**201**、
  `Content-Location: /api/v1/plugins/{name}`、响应体 `{plugin, report}`
  （report 含 `probes` 等，见上）；同名插件仍是 **409 `plugin_exists`**
  （不静默更新）；
- URL 安装没有 multipart 的 `subdir` / `secrets` 请求字段：包里声明的凭据必须
  已在 vault，否则 422 `plugin_secrets_required`；多插件归档 → 422
  `multiple_plugins`（`candidates` 用于回填 `#subdir=`）；
- 包 > 64 MiB → **413 `upload_too_large`**（先看 `Content-Length`，再对流式字节
  累加兜底，都在下载闸门内完成）；
- 远程更新 `POST /api/v1/plugins/{name}/update` **仍是 501
  `source_url_unsupported`**（本次只做新装）。

错误：

```jsonc
// 400：URL 本身不合法，或目标地址不允许
{"detail": {"code": "invalid_source_url", "field": "source_url",
            "reason": "loopback"}}
// 502：下载失败；仅 upstream_status 附带上游状态码
{"detail": {"code": "fetch_failed", "reason": "upstream_status", "status": 404}}
```

- `invalid_source_url`（400）的 `reason`：URL 形状 `missing` / `invalid_body` /
  `too_long` / `malformed` / `unsupported_scheme` / `credentials_not_allowed` /
  `missing_host` / `missing_port` / `invalid_host` / `unsupported_forge_path`；
  目标地址 `loopback` / `private` / `link_local` / `unspecified` / `multicast` /
  `broadcast` / `reserved` / `documentation` / `unique_local`。地址检查覆盖 URL
  字面量与 DNS 解析结果（IPv4-mapped IPv6 按内嵌 IPv4 判），重定向的每一跳也
  重复这套检查；
- `fetch_failed`（502）的 `reason`：`dns` / `connect` / `timeout` / `redirect` /
  `body` / `upstream_status`（后者带 `status`）。`redirect` 只在重定向链无法
  安全跟随时出现（缺 `Location` / 非 https / 超过 5 跳）；合法 3xx 会逐跳校验
  后继续。上游响应体与 reqwest 错误原文不返回给客户端，只进服务端日志；
- 出站闸门：只允许 https；禁止 reqwest 自动跟随，由安装器手动跟随最多 5 跳并对
  每跳重新校验 scheme / 公网地址 / DNS 钉住；不读代理环境变量；30 s 总超时
  （建连 10 s）；只允许公网目标。

### 3.2 内置包安装（`POST /api/v1/plugins/bundled/{pack}/install`）

`{pack}` 接受目录名（`langalpha_market_data`）或 marketplace 规范名
（`langalpha-market-data`）。服务端从 `assets/plugins/<pack>/plugin.json` +
README + 由 `assets/mcp/<pack>.json` 生成的 `mcp.json` 组装包，走与上传 / URL
安装相同的校验与 fan-out；**不读 GitHub、不下载归档**。响应 201 +
`Content-Location` + `{plugin, report}`。

- 可选请求体 `{"secrets": {"FMP_API_KEY": "…"}}`：与 multipart 的 `secrets`
  同义，写入用户 vault；缺省时组件报 `needs_secrets`，整包仍成功；
- 未知 `{pack}` → 404 `plugin_not_found`；内置资产损坏 → 500
  `bundled_package_invalid`（构建期 bug）；同名插件 → 409 `plugin_exists`。

### 3.3 沙箱落地（ADR 0054）

装完不只是在库里加行。`mcpServers.<key>` 带 `sandbox` 块的条目，安装器在
**同一次请求里**把它落到这个用户的沙箱：`source.git` 拉源码 → `install[]` 顺序执行
→ `start[]` 后台起 → `health` 轮询 → 跑一次 `tools/list` 把工具快照写回。**控制面
一个 MCP 进程都不 spawn**，全部经沙箱执行面（ADR 0011）。

`ProvisionReport`（`plugins.provisioning` 列 / 安装响应 `report.provisioning` /
`POST …/provision`）：

```jsonc
{
  "status": "installed",          // installed | partial | failed | sandbox_unavailable
                                  // installed = 每台都 installed/skipped；partial = 成了
                                  // 至少一台但另有失败；failed = 一台都没成
  "provisioned_at": "2026-12-04T00:00:00+00:00",
  "content_hash": "sha256:…",     // 幂等键：整包内容指纹
  "root": "<沙箱内 .roostbot/plugins/<plugin>>",
  "reason": null,                 // sandbox_unavailable 时必填
  "servers": {
    "astock": {
      "status": "installed",      // installed|skipped|failed|blocked_secrets|timeout
      "source": "https://github.com/JingxuanC/astock-data-mcp",
      "install_exit": 0,
      "health": "127.0.0.1:50052",
      "duration_ms": 41233
    },
    "wechat": {
      "status": "failed",
      "reason": "install 第 1 条退出码 1",
      "log_tail": "…最后 4 KiB（已脱敏）…"
    }
  }
}
```

- **幂等**：`<插件根>/.provisioned` 记 `content_hash` 与逐台终态。指纹没变且请求
  不带 `force` ⇒ 一条命令都不跑，**原样回放上次那份报告**（含上次的失败：同一个
  坏包不会每装一次都重来一遍，想硬重跑给 `force`）。换了包内容、`content_hash`
  变了就自动重跑。
- `force: true` 忽略指纹重跑全部条目——装依赖超时之后接着补就是靠这个
  （`cargo` / `uv` / `pip` 都是增量的）。
- **预算**：单条 `install` 600 s，整包 1800 s。超了那台报 `timeout`（**不是**
  `failed`：可重跑）。整包预算用光时剩下的条目全部 `timeout`。
- `sandbox.env` 里凡是名字像密钥的键（含 `TOKEN` / `KEY` / `SECRET` /
  `PASSWORD` / `PASSWD` / `CREDENTIAL`），值**必须**写 `${vault:NAME}`，写字面值
  直接被拒；`${vault:NAME}` 在 vault 里查不到 ⇒ 该台 `blocked_secrets`，
  命令一条都不跑（宁可不动，也不带着一句字面量 `${vault:NAME}` 起进程）。
- **没有执行面**（工作区没起 / 部署没有 provider）⇒ 报告 `status =
  "sandbox_unavailable"` + `reason`，**不写指纹**（下次工作区就绪会重跑）。
  安装请求仍是 **201**（行照写、组件照落库），只是 `report.provisioning.status =
  "sandbox_unavailable"` 并带一条 `sandbox_unavailable` warning 诊断；
  `POST …/provision` 的契约里这种情形是 **409 `sandbox_unavailable`**。
- **两个开关，不是一个**：`ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off` 只管本机制（关掉后
  同样返回 `status = "sandbox_unavailable"`，reason 说明是本部署关了，落地整段跳过；
  `provisioning` 只有"这个插件根本没有带 `sandbox` 块的条目"时才是 `null`）。**执行面
  本身还得可用**，否则永远是 `sandbox_unavailable`：`local` provider 默认**禁用**
  （宿主进程没有隔离），自托管 / 开发机要 `ROOSTBOT_ALLOW_LOCAL_EXEC=1`；docker /
  daytona 走各自 provider（`ROOSTBOT_SANDBOX_PROVIDER`，daytona 还要机器起来）。
  两者都不可用时报告是 `sandbox_unavailable` + `reason`，安装仍是 201。
- **`POST …/provision` 的两个 400**：插件里没有带 `sandbox` 块的条目 ⇒
  `plugin_has_no_sandbox_servers`；控制面没有这份包树的留档 ⇒
  `plugin_package_unavailable`，提示重装。留档在**执行面检查之前**就做了，所以
  "装的时候没有沙箱"不会导致以后补不上（补上执行面之后直接
  `POST …/provision {"force": true}` 就能重跑）。**409 `sandbox_unavailable` 只在
  这条显式重跑的路径上出现**，安装期永远是 201 + 报告里 `unavailable`。
- 卸载（`DELETE /plugins/{name}`）会顺手拆掉沙箱里这个插件的目录、进程与控制面留的
  包树留档；拆不掉（机器已经没了、执行面不可用）**不拦卸载**，只记日志——否则一个
  挂掉的沙箱会把插件永久钉在列表里。
- 端口：v1 **不分配、不仲裁**，由包清单写死。同一沙箱里多个包共用网络命名空间，
  作者必须自己保证不撞车（`quant-mcp` 因此把 `causal-chain` 挪到 50060、
  `kronos` 挪到 50061）。见 `docs/contracts/mcp.md` §8。

---

## 4. 市场（1 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/marketplace` | 读**编进二进制**的插件目录（`assets/plugins/<pack>/plugin.json`，issue #34） |

```jsonc
{
  "configured": true,
  "name": "dsalpha plugin packs",
  "description": "…",
  "url": "https://github.com/roost-infra/dsalpha",
  "source": "bundled",
  "vocabulary": {"assets": [], "regions": [], "data": []},
  "entries": [ /* MarketplaceEntry，见 apps/web/src/pages/ChatAgent/utils/api/marketplace.ts */ ]
}
```

- 条目来自 `crates/roostbot-api/src/plugin_catalog.rs` 用 `include_str!` 嵌入的
  10 个包（9 个从 dsalpha 迁来 + `quant-mcp`）；`plugin.json` 是唯一事实，分类 /
  `icon_url` / `source_url` 是展示层派生（详见 `assets/plugins/README.md`）；
- 前端读 `entries`：旧的 `{"plugins": [], "source": "static"}` 形状**已废弃**；
  `ROOSTBOT_MARKETPLACE_FILE` / `marketplace.json` 不再参与响应；
- 目录坏了（资产不是合法 JSON / 含未知字段）→ **500 `marketplace_invalid`**：
  回空列表会把构建期资产损坏伪装成"目录为空"。

---

## 5. 页面插件（2 条）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/page-plugins` | `{"page_plugins": [ … ]}`（空数组是合法状态） |
| `PATCH` | `/api/v1/page-plugins/{plugin_id}` | upsert：`{"enabled"?: bool, "config"?: object}` |

```jsonc
{"plugin_id": "content-desk", "enabled": true, "config": {}, "created_at": "…", "updated_at": "…"}
```

- `plugin_id` 是**前端静态目录里的标识**（`^[a-z0-9-]{1,64}$`），不是 uuid，
  也不要求先装过同名插件；格式不对 → 400 `invalid_plugin_id`；
- `enabled` 与 `config` 省略 = 不改；两个都省略 → 400 `invalid_page_plugin_patch`；
  `config` 不是对象 → 400 `invalid_config`；新建时默认 `enabled=false`、`config={}`；
- 没有 POST / DELETE：页面插件只能被启停与配置，不需要"凭空创建"入口。

---

## 6. 内容台（2 条）

内容台是**用户自己的 JSON 文档** + 7 个服务端 op（语义对齐 dsalpha
`src/server/app/content_desk.py`）。**没有第二个 AI 入口**：AI 的生成 / 改写 /
发布走主 Chat，内容台不排队、不伪造进度。

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/content-desk/state` | **读或建**（单行 upsert，幂等）→ `{state, revision}` |
| `POST` | `/api/v1/content-desk/ops` | 乐观 `revision` + 7 个 op |

状态：`status ∈ {idea, draft, ready, published}`、`kind ∈ {note, link, quote,
topic, clip}`、默认风格 `style-default`；`revision` 从 0 起，成功写入 +1。

```jsonc
// GET state —— 首次读返回默认文档（存储层建一行），之后重复读幂等
{"state": {"version": 1, "items": [], "metrics": [], "styles": [ … ],
           "activeStyleId": "style-default"},
 "revision": 0}

// POST ops —— {"revision": 0, "ops": [{op, …}]}（也接受单个 op 对象）
200 {"state": { … }, "revision": 1}

// revision 不匹配
409 {"detail": {"code": "revision_conflict", "current": 3}}
// 未知 op
400 {"detail": {"code": "unsupported_op", "op": "generate",
                "known_ops": ["add_item","update_item","delete_item","add_style",
                              "set_active_style","add_metric","delete_metric"]}}
// state 超过 512_000 字节
413 {"detail": {"code": "state_too_large", "limit_bytes": 512000}}
```

- 7 个 op：`add_item` / `update_item` / `delete_item` / `add_style` /
  `set_active_style` / `add_metric` / `delete_metric`；
- `update_item` / `delete_item` 按 id 找不到 → 404 `content_not_found`；
- 畸形请求 → 400 `invalid_ops`（`field: "ops"`）；op 校验发生在任何写入之前。

---

## 7. 计费（1 条，只查 Console）

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/v1/billing/roost` | 调用 `{ROOSTBOT_CONSOLE_BASE_URL}/api/auth/validate`（#234 Console validate） |

- 传输安全：`https://`，或回环 HTTP（`localhost` / `127.0.0.1` / `::1`）；
  非回环 `http://` 在启动期直接拒绝（公网部署不接受明文凭据）；
- 未配置 → **503 `console_unconfigured`**（不回空账单、不回 0）；
- 配了 → 把上游的**状态码与响应体原样**返回（上游 4xx/5xx 也是原样：
  那是上游对这次查询的回答，不是本服务的故障）；
- 上游不可达 / 超时（10 s）→ 502 `console_unavailable`；
- 透传的头只有 `Content-Type` 与 `Retry-After`；`Authorization` 原样带给 Console
  （Console 由运维配置，同一信任域），本服务**不存储**任何计费凭据；
- **不转发同名的 `/api/v1/billing/roost`**：Console 不提供该路径；用户 → 组织
  的 resolve 在 Console 侧完成，未登录 / 无 org 的 401/403 原样透传；
- **不建计费表/订单表**、不缓存、不算账（计费本体在 `roost-console`）。

### 7.1 套餐选择与支付（#235）

前端 `PlanPanel` 的套餐卡片、SKU（`plan_*` / `trial_*` / `credit_*`）与价格保持
与 Console 一致；下单与轮询走部署层的**同源代理**：

| 前端调用 | 去向 |
|---|---|
| `POST /console-api/v1/billing/orders` | nginx → `https://www.roostbots.com/console-api/...` |
| `GET /console-api/v1/billing/orders/{id}` | nginx → Console（轮询到 `fulfilled`） |

- nginx 透传 `Authorization`、`Content-Type` 并保留 Console 的响应头；
- **支付回调由 Console 接收**，roostbot 没有回调端点、没有订单表，也不参与定价；
- 未配置 Console（503 `console_unconfigured`）或未登录 / 无 org（401/403）时，
  `PlanPanel` 的购买按钮为 disabled，不显示可购买状态。

---

## 8. 存储（迁移 0018 + 0023 + 0062 + 0096）

```
plugins(id, user_id, workspace_id?, name, version, description?, manifest jsonb,
        mcp_document jsonb?, readme text?, components jsonb, source_ref text?,
        content_hash, package_manifest jsonb, provisioning jsonb?,
        enabled, installed_at, updated_at)   unique (user_id, name)
page_plugins(id, user_id, plugin_id, enabled, config jsonb, created_at, updated_at)
        unique (user_id, plugin_id)
content_desk_state(user_id pk, payload jsonb, created_at, updated_at)

-- 0023
skills(..., source_plugin text?, enabled boolean not null default true)
mcp_servers(..., source_plugin text?)
```

- `skills` / `mcp_servers` 上的部分索引 `(user_id, source_plugin)` /
  `(workspace_id, source_plugin)` 是卸载 / 启停的定位器；
- P2（0062）：`plugins` 加 `content_hash text not null default ''`（整包规范化
  sha256，空串 = 0062 之前的旧行）；新表
  `plugin_subagents(id, user_id, name, display_name, description, instructions,
  enabled, source_plugin, created_at, updated_at)`，唯一索引
  `(user_id, lower(name))`，provenance 索引 `(user_id, source_plugin)`；
- ADR 0054（0096）：`plugins` 再加两列——`package_manifest jsonb not null
  default '[]'`（整棵包树的 `[{path,size,sha256}]`，**只存清单不存字节**；字节留在
  控制面的 `<data_dir>/plugin-packages/<user_id>/<plugin>/sha256%3a<hex>/`（目录段把
  `content_hash` 里的 `:` 按 `%XX` 转义，插件名本身符合 `^[a-z0-9-]{1,64}$` 不用转），沙箱被
  重建后靠它重新 stage）与 `provisioning jsonb`（最近一次落地的 `ProvisionReport`，
  写入前脱敏）。`provisioning` 的 `null` 是**独立状态**："从没落地过"，与"落地过但
  失败了"（有报告、`status != installed`）语义不同，所以缺省不是 `'{}'`。两列都
  不是并发不变量：安装事实的权威仍是 `content_hash` / `components`。
- `Stores` 仍只加**一个字段**（`plugins: Arc<dyn PluginStore>`）；fan-out 直接
  复用既有的 `skills` / `mcp` store；
- 内存实现（无数据库模式 / 契约测试）与 Postgres 实现逐条对齐语义。

---

## 9. 明确不做 / 与 dsalpha 的差距

- **远程来源**：已实现 `POST /plugins` 的 `{source_url}` URL 安装（仅公网
  http/https，见 §3.1）；git / archive 等其它来源与远程更新仍 501。
- **sse-upgrades**：501；legacy `sse` 条目按原样装成 `sse` server，
  探测 / 升级成 streamable HTTP 属 MCP 细节（mcpp 批次）。
- **secrets / bindings**：包里的 `env` / `headers` 内联明文不落库、不写 vault
  （P2 只把显式声明 / 本次上传的凭据值写进用户级 vault）；没有
  `POST /plugins/{name}/bindings`，`{"secret": "NAME"}` 绑定随包带着走，
  不在服务端单独管理；
- **多文件技能归档**：`skills` 表只有一个 `content` 字段，`references/` 等按
  约定拼进正文；dsalpha 的多文件归档 / 对象存储不在 v1。
- **命令组件**：dsalpha 的 slash command 不在本批；`agents/<name>.md` 已在 P2
  装成 `subagent`（报告里因此有三种 `kind`，见 §3）。
- **部分道具**：安装整体不是事务（先占名 → fan-out → 报告；失败回滚已写行），
  与 dsalpha 的取舍一致。
- **沙箱落地的三处留白**（ADR 0054 v1 的已知边界，详见 `docs/contracts/mcp.md`
  §8）：端口不分配 / 不仲裁（由包作者写死）；没有 per-server 安装预算（只有单条
  600 s / 整包 1800 s）；`sandbox.env` 的值不能引用 `${PLUGIN_ROOT}` /
  `${PLUGIN_DATA}` / `${SERVER_ROOT}`（只有 `install` / `start` 的 argv 支持）。
- **市场写操作 / 远端商店**：只读本地静态清单，也不做缓存。
- **内容台生成**：需要模型流水线与发布通道，v1 只持久化 state。
- **计费本体**：属 `roost-console`，本服务只转发。

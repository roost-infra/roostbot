# 契约：Computer（用户的机器）

> 状态：**已定稿，待实现**（批次 11）
> 关系：`users → computers → workspaces → threads`（ADR 0014）
> 参考实现：dsalpha `migrations/versions/046_computers.py`、`src/server/models/computer.py`、
> `src/server/services/computer_manager/`（18 个分片）

---

## 1. 为什么有这一层

工作区（Workspace）是**机器里的一个目录**（`<root_dir>/<dir_name>`），
Computer 是**跑这些目录的那台沙箱**。**基数 1:N**——一台机器挂多个工作区
（dsalpha `create_workspace_on_computer` / `shared-sandbox` 是同一模型）。

没有这一层时：`workspaces.root_path` 是控制面的绝对路径，文件只能落在 API 服务器上，
`always-on` / `resource_tier` / `make-primary` / `ssh 自带机` 全都没有安放之处。

有这一层后：文件在机器里，机器可以在 docker / daytona / e2b / ssh 上，
控制面只做编排——这也是批次 10 的 `SandboxProvider` 存在的意义。

---

## 2. 对象

```jsonc
{
  "id": "01a2...",
  "owner_id": "user-...",
  "kind": "docker",              // docker | daytona | e2b | ssh   （local 仅自托管，不对外）
  "name": "我的机器",             // 用户内唯一；缺省用默认名
  "is_primary": true,            // 每人恰好一台
  "status": "running",
  "resource_tier": "standard",   // standard | performance | max | xlarge
  "is_always_on": false,
  "root_dir": "/home/agent",     // 机器内根；工作区是它下面的子目录
  "os_platform": "linux",        // linux | macos | windows
  "region": "us-east",           // provider 支持才有，否则 null
  "last_activity_at": "...",     // 空闲回收依据
  "stopped_at": null,
  "created_at": "...",
  "updated_at": "..."
}
```

**永不出现在响应里的字段**（内部列）：`provider_ref`（供应商沙箱 id）、
`provider_config`（含凭据引用）、`platform_secret_version`、`mcp_config_version`、
`layout_version`、`artifacts`（内部清单）。

### 2.1 状态机

```
creating ──→ starting ──→ running ──→ stopping ──→ stopped
    │            │            │                        │
    └────────────┴────────────┴──→ error ───────────────┘
                                      │
                                      └──→ deleted（终态）
```

- **可启动集合** = `stopped` ∪ `creating`（`creating` 也算：create 绑好沙箱后崩溃会停在
  `creating`，它必须还能被 start 拉起，否则机器永远卡死）。
- `deleted` 是终态，**tombstone 不占唯一名额**（见 §2.2）。
- `error` 只能由 `reconnect` / `reinstall` 离开。

### 2.2 唯一约束（与 dsalpha 046 一致）

| 约束 | 作用 |
|---|---|
| `unique (kind, provider_ref) where provider_ref is not null and status <> 'deleted'` | 一个供应商沙箱只绑一台机器 |
| `unique (user_id) where is_primary and status <> 'deleted'` | 每人恰好一台主机器 |
| `index (user_id, status)` | 列表页 |
| `index (user_id) where is_always_on` | always-on 配额查询 |
| `index (status, last_activity_at)` | 空闲回收扫描 |

**tombstone 必须排除**：`deleted` 行若保留 `is_primary=true`，会永久占住主机器名额，
用户下一次设主机器必然 409。

### 2.3 资源档位

| `resource_tier` | 含义 | provider 支持 |
|---|---|---|
| `standard` | 默认，基础 CPU/内存 | 全部 |
| `performance` | 加倍 | docker/daytona/e2b |
| `max` | 更高 | daytona/e2b |
| `xlarge` | 最高 | **仅 e2b** |

规则（来自 dsalpha `_tiers.py`）：

1. 配置里删掉的档位，**旧机器仍能启动**（按它记录的档位起），不允许因为改配置卡死；
2. 高档位扩容失败**不能降级按 base 返回**——宁可让 start 失败并报 `insufficient_capacity`，
   否则用户付了钱拿到的是小机器；
3. `ss h` 机器只有一档（大小是它自己的），`resource_tier` 恒 `standard`。

---

## 3. 端点（28 条）

### 3.1 生命周期

| 方法 | 路径 | 要点 |
|---|---|---|
| `GET` | `/api/v1/computers` | 自己的全部；按 `updated_at` 倒序 |
| `POST` | `/api/v1/computers` | 见 §3.2；201 + `Content-Location` |
| `PATCH` | `/api/v1/computers/{id}` | 只改 `name` / `description`；`kind`、`resource_tier` 不可改（要换 = 重建） |
| `DELETE` | `/api/v1/computers/{id}` | 软删 + 异步销毁供应商侧；**必须先解绑工作区**（§5） |
| `POST` | `/api/v1/computers/{id}/start` | 幂等；`stopped`/`creating` 可起 |
| `POST` | `/api/v1/computers/{id}/stop` | 可恢复；卷保留 |
| `POST` | `/api/v1/computers/{id}/reconnect` | 从 `error` 恢复：重新探活并绑定 |
| `POST` | `/api/v1/computers/{id}/reinstall` | 重建系统（**工作区文件按 backup 恢复**，见 `files-backup`） |
| `POST` | `/api/v1/computers/{id}/spec` | 改档位，**停机后生效**；返回 `{resource_tier, applies_at}` |
| `POST` | `/api/v1/computers/{id}/always-on` | `{enabled: bool}`；受配额限制 |
| `POST` | `/api/v1/computers/{id}/make-primary` | CAS 切换主机器 |
| `GET` | `/api/v1/computers/{id}/events` | SSE：状态迁移与生命周期事件 |
| `GET` | `/api/v1/computers/{id}/storage` | `{disk, workspaces, other_bytes, live, stale}`，并保留 `{used_bytes, quota_bytes}`。`live=false` 时前端不把读数当成刚量的 |
| `POST` | `/api/v1/computers/{id}/files-backup` | 立刻备份工作区文件；`{backup_id}` |
| `GET` | `/api/v1/computers/providers` | 本部署可用的 `kind` 列表（含能力位） |

### 3.2 创建请求体

```jsonc
{
  "name": "我的机器",             // 可选；用户内唯一，缺省给默认名
  "kind": "docker",               // 可选；缺省 = 部署默认，必须在 providers 列表里
  "resource_tier": "standard",
  "os_platform": "linux",         // 可选
  "os_image": "ubuntu-24.04",     // 可选
  "region": "us-east",            // 可选
  "files_backup": true,           // 默认 true；kind=ssh 才允许关
  "ssh": {                        // kind=ssh 必填；其它 kind 传了要 400
    "host": "10.0.0.5", "port": 22, "username": "hjx", "host_key": "ssh-ed25519 AAAA..."
  }
}
```

校验顺序（错误码见 §4）：

```
name 合法（1..255，用户内唯一） → kind 在可用列表 → tier 被该 kind 支持
→ ssh 与 kind 匹配 → always-on 配额（若请求就带）→ 建行(status=creating) → 起沙箱
```

**建行先落库**：`provider_ref` 还没有，但行必须有——否则起沙箱失败就没有账可查。

### 3.3 桌面与浏览器（会话 / 截图 / WS 帧流 / 键鼠）

```
GET  /computers/{id}/desktop/sessions        会话历史（最近 50 条，含已结束）
POST /computers/{id}/desktop/session         开会话 {role} → {session_id, ticket, ws_url, transport, role}
DELETE /computers/{id}/desktop/session/{sid} 关会话（end_reason="released"）
POST /computers/{id}/desktop/takeover        接管（旧 control end_reason="taken_over"）
POST /computers/{id}/desktop/screenshot      image/png（服务端 ≤2fps 缓存）
GET  /ws/v1/computers/{id}/desktop           桌面帧流 + 键鼠回传（WS，ticket 鉴权）
POST /computers/{id}/browser-quality         浏览器画质档位（仍 501 desktop_unsupported）
```

仲裁规则：`view` 可多条并存；`control` 每台机器同时至多一条（已有 → 409
`desktop_control_busy`）；control 空置 10 分钟惰性结束（`idle_timeout`）。
响应字段以 `apps/web/src/pages/Computers/desktopApi.ts` 为准：`DesktopSession`
是 `{session_id, ticket, ws_url, transport, role}`，`DesktopSessionSummary` 是
`{session_id, role, started_at, ended_at, end_reason}`。

`transport="screenshot"`、`ws_url="/ws/v1/computers/{id}/desktop"`（相对路径；
浏览器按当前 origin 换 `ws` / `wss`）。没有桌面能力的部署 / 机器（docker、local、
ssh，或未配置桌面运行时）返回 **501 `desktop_unavailable`**，前端据此隐藏入口；
不伪造截图 / 空 base64。

#### WS 协议

握手凭据是 `POST .../desktop/session` 返回的 ticket，放在
`Sec-WebSocket-Protocol: dsalpha.desktop, <ticket>`。**不接受 query token**：
URL 会进代理 / Referer / 访问日志，而 subprotocol 只回选协议名。浏览器
`WebSocket` 不能设置 `Authorization`，所以这是浏览器可用的唯一干净通道。
服务端回选 `dsalpha.desktop`；ticket 缺失 / 过期 / 不匹配 → 升级前 **401
`desktop_ticket_invalid`**。

下行（JSON 文本帧）：

```
{type:"ready", session_id, role:"view|control", transport:"screenshot", fps:2}
{type:"frame", png_b64, ts, width, height}   ≤2fps，latest-wins；与 REST 截图共享缓存
{type:"ping", ts}                            15 秒一次；客户端回 pong
{type:"pong", ts}
{type:"error", code, message?}
```

上行（JSON 文本帧）：

```
{type:"mouse", action:"move|click|down|up", x, y, button?:"left|right|middle", double?}
{type:"keyboard", action:"type|key|combo", text?|key?|keys?, modifiers?:["ctrl","alt","shift","cmd"]}
{type:"pong"}
```

只有**活跃 control** 会话能注入输入；view 回 `desktop_read_only`，会话被释放 /
接管后回 `desktop_session_ended` 并关闭。输入按每条连接 30 条/秒限流，坐标
≤32767，文本 ≤2048 字符。Daytona computer_use 没有单独的 mouse-down/up 端点，
`down` 记录位置、`up` 折叠成一次 click（不假装支持长按拖拽）。

首帧到达即 `connected`；2fps 采集任务只覆盖一条待发帧，慢连接不会积压。
WS 断开 → 会话以 `end_reason="disconnected"` 结束，control 立刻恢复给 agent。
WS 连不上时前端回退到 `POST .../desktop/screenshot` 5 秒轮询（只读）。

#### agent gate

线程工作区绑定电脑时，agent 的 `run_command` / `execute_code` 在装配时套一层
gate：这台电脑存在活跃 control 会话（人正在看/操作）时返回稳定 code
`desktop_controlled_by_human`，工具**不执行**；用户释放、WS 断开或 control 空置
10 分钟（`idle_timeout`）后自动恢复。拒绝与放行都写结构化审计日志
（`target=roostbot::audit`，`event=desktop_agent_blocked|desktop_control_released`）。

### 3.4 SSH 自带机（`kind=ssh`）

```
GET  /computers/ssh/key                        用户的 SSH 客户端公钥 + 指纹 + authorized_keys 命令
POST /computers/ssh/pairings                   发起配对 → {token, expires_at}
GET  /computers/ssh/pairings/{token}           查询配对状态
POST /computers/ssh/pairings/{token}/connect   确认连接（服务端 ssh 探活）
POST /computers/ssh/probe                      探活一台主机，不建机器
GET  /computers/{id}/ssh                       该机器的连接信息（**不含私钥**）
```

安全约定：

- 私钥由服务端生成并加密保存（与 `user_api_keys` 同级：密文 + 指纹，永不回显）；
- `host_key` 必填（首次信任），之后不一致 → 409 `host_key_mismatch`（防中间人）；
- `GET /computers/{id}/ssh` 只回 `{host, port, username, fingerprint}`。

---

## 4. 错误码

| 场景 | 状态 | `detail.code` |
|---|---|---|
| 机器不存在 / 非本人 | 404 | `computer_not_found` |
| `kind` 不可用 | 400 | `invalid_kind` |
| `resource_tier` 不被该 kind 支持 | 400 | `invalid_tier` |
| ssh 字段与 kind 不匹配 | 400 | `invalid_ssh_spec` |
| 名字重复 | 409 | `computer_name_taken` |
| 主机器名额冲突（CAS 输） | 409 | `primary_conflict` |
| always-on 配额满 | 409 | `always_on_quota` |
| 状态不允许该动作（如 running 时 start） | 409 | `invalid_state`（带 `current`） |
| 删除时仍有工作区绑定 | 409 | `computer_has_workspaces`（带 `workspace_ids`） |
| 容量不足（高档位扩不出来） | 503 | `insufficient_capacity` |
| 供应商暂时不可用 | 503 | `provider_unavailable` |
| 桌面能力未实现（浏览器批次） | 501 | `desktop_unsupported` |
| 没有桌面运行时 / 机器不支持桌面 | 501 | `desktop_unavailable` |
| 已有 control 会话，需 takeover | 409 | `desktop_control_busy` |
| WS ticket 缺失 / 过期 / 不匹配 | 401 | `desktop_ticket_invalid` |
| host key 不一致 | 409 | `host_key_mismatch` |

**所有 404 不区分"不存在"与"不是你的"**（不泄露存在性）。

---

## 5. 与 Workspace 的关系

1. `workspaces.computer_id` 可空：`null` = 控制面本地（自托管/开发），文件走 `LocalFs`；
2. 工作区创建时若没指定，落在**主机器**上；
3. 文件接口按 `computer_id` 选 `ExecServer`——`LocalFs` 与 `SandboxFs` 同一个 trait；
4. **移动工作区 = 换 computer_id**，走批次 1 的 `move` 语义（v1 只支持"同机器内移动"，
   跨机器迁移需要 `files-backup` + 恢复，放 11b）；
5. `DELETE /computers/{id}` 前必须没有绑定工作区，否则 409 并要求先 `move` 或删。

### 5.1 provider 漂移与对账（reconcile）

供应商侧可能在我们不知情时回收沙箱（配额、闲置、风控）。规则：

- 任何 exec 失败先 `classify_error`：`Gone` → 标 `status=error` 并保留 `provider_ref` 作线索；
- `reconnect` 重新 `get` 一次：拿到就恢复 `running`，拿不到就 `reinstall` 重建；
- 重建后 `provider_ref` 换新，**旧值不覆盖**（写进 `provider_config.history` 便于仲裁）。

---

## 6. v1 范围（明确）

| 做 | 不做（批次 11b 或永久） |
|---|---|
| 列表/创建/改名/删除 | 桌面会话（noVNC）与截图 |
| start / stop / reconnect | 浏览器画质档位 |
| spec（停机生效） | 跨机器迁移工作区 |
| always-on（含配额） | 机器组（一用户多机并行调度） |
| make-primary（CAS） | 网络/端口自定义 |
| events（SSE） | 计费明细（归 `roost-console`） |
| storage / files-backup | Windows/macOS 桌面 |
| providers 列表 | claude-code 的机器绑定（依赖 CLI 登录流程） |
| ssh 五条（key/pairings/probe/ssh） | |

---

## 7. 迁移（`0016_computers.sql`）

```sql
create table computers (
    computer_id uuid primary key,
    user_id text not null references users (id) on delete cascade,
    kind text not null check (kind in ('docker','daytona','e2b','ssh')),
    provider_ref text,
    name text not null,
    is_primary boolean not null default false,
    status text not null default 'creating'
        check (status in ('creating','starting','running','stopping','stopped','error','deleted')),
    resource_tier text not null default 'standard',
    is_always_on boolean not null default false,
    os_platform text,
    os_image text,
    region text,
    root_dir text not null default '/home/agent',
    provider_config jsonb not null default '{}'::jsonb,
    last_activity_at timestamptz,
    stopped_at timestamptz,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create unique index computers_kind_provider_ref on computers (kind, provider_ref)
    where provider_ref is not null and status <> 'deleted';
create unique index computers_one_primary_per_user on computers (user_id)
    where is_primary and status <> 'deleted';
create index computers_user_status on computers (user_id, status);
create index computers_always_on on computers (user_id) where is_always_on;
create index computers_status_activity on computers (status, last_activity_at);

alter table workspaces add column computer_id uuid references computers (computer_id) on delete restrict;
```

`on delete restrict` 是有意的：删机器必须先把工作区挪走（§5.5）。

---

## 8. 验收（可执行）

1. `POST /computers` → 201，`status` 从 `creating` 变 `running`（docker provider 真实起容器）
2. 同 `kind+provider_ref` 不能建第二台（唯一索引，直接 SQL 验 23505）
3. `make-primary` 并发两次 → 一个 200、一个 409 `primary_conflict`
4. `DELETE` 有工作区的机器 → 409 `computer_has_workspaces`
5. `stop` 后 `start`：工作区文件仍在（挂卷未丢）
6. `resource_tier=xlarge` + `kind=docker` → 400 `invalid_tier`
7. 无桌面运行时：`desktop/sessions` 回 200 空历史，`desktop/session` 回 501 `desktop_unavailable`
8. `kind=ssh` 缺 `ssh` 字段 → 400；带 `ssh` 但 kind=docker → 400
9. `always-on` 超过配额 → 409 `always_on_quota`
10. `GET /computers/{id}` 响应里不含 `provider_ref` / `provider_config`

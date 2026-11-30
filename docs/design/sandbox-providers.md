# 沙箱 provider 层：docker + daytona

> 结论：把"机器生命周期"和"机器内执行"拆成两个 trait（都在 `roostbot-exec`），
> 实现放进新 crate `roostbot-sandbox`。工具层只依赖 `ExecServer`，控制面只依赖
> `SandboxProvider`。docker 与 daytona 同时迁过来，`local` 留作自托管开关。
>
> 迁移自 dsalpha `src/ptc_agent/core/sandbox/`（`runtime.py` 778 行 + `docker.py` 1140 行
> + `daytona.py` 554 行 + `daytona_runtime.py` 420 行 + 一批 `_*.py`）。
> 对照 `docs/contracts/execution-placement.md`：容器是"loop 的宿主 + 工具的沙箱"。

---

## 1. 为什么拆两层，而不是照搬 dsalpha 的 `SandboxRuntime`

dsalpha 的 `SandboxRuntime`（`runtime.py:287`）是一个约 30 个抽象方法的单接口：

| 组 | 方法 | 谁真正需要 |
|---|---|---|
| 生命周期 | `start / stop / delete / get_state / refresh_state / recover_from_error` | 控制面 |
| 执行 | `exec / exec_as_root / open_stream` | 工具层 |
| 文件 | `upload_file(s) / download_file(_stream) / list_files` | 工具层 |
| 会话 | `create_session / session_execute / session_command_logs / session_logs / list_sessions / delete_session` | 后台任务（我们还没有） |
| 环境 | `update_env / replace_env / update_secrets` | 平台密钥（不做） |
| 预览/桌面 | `get_preview_url / get_preview_link / desktop_stream / start_desktop / ssh_command` | 前端 iframe / 远端桌面（不做） |
| 能力/指标 | `archives / autostops / exec_output_cap / reports_metrics / get_metadata` | 混合 |

问题不是方法多，而是**两组调用方被耦合**：

1. **工具层被迫认识 provider**。工具只需要"跑命令、读写文件"四个动作，却要拿到一个
   带桌面/预览/会话的宽接口，于是每个 provider 都要为不支持的能力写
   `NotImplementedError`（docker 的 `archive`、e2b 的 `open_stream`…），
   测试要覆盖一堆"应该抛错"的路径，新增 provider 时抄错一个默认值就静默走错分支。
2. **"换执行后端"和"换机器"被绑死**。控制面要的是"开一台、查状态、停掉"；
   拿到 Daytona 的 handle 后，工具层却可以直接 `stop` 它 —— 一个回合内的工具调用
   有能力把整台机器关掉，这是权限边界问题，不只是设计洁癖。
3. **能力差异只能靠运行时探测**。`runtime.py` 里满屏 `ClassVar` 布尔
   （`archives`、`autostops`、`updates_env`、`mounts_livefs`…）+ `hasattr`，
   说明书和实现容易漂移。

我们拆成两个 trait：

```rust
// roostbot-exec::ExecServer —— 机器内执行（工具层唯一依赖）
async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError>;
async fn read_file(&self, path: &str, policy: &SandboxPolicy) -> Result<String, ExecError>;
async fn write_file(&self, path: &str, contents: &str, policy: &SandboxPolicy) -> Result<(), ExecError>;
async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError>;

// roostbot-exec::SandboxProvider —— 机器生命周期（控制面唯一依赖）
fn kind(&self) -> SandboxProviderKind;
async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError>;
async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError>;
async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError>;      // 可恢复
async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError>;   // 释放计算
async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError>;    // 销毁
async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError>;
async fn metadata(&self, handle: &SandboxHandle) -> Result<serde_json::Value, ExecError>;
fn classify_error(&self, err: &ExecError) -> SandboxFailureKind;
async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError>;
```

两层之间唯一的连接点是 `exec_server(handle)`：控制面拿到机器后，把"机器里的执行器"
交给工具层，工具层从此只看见 4 个方法。**新增 provider 永远不改工具代码**。

沙箱策略（`SandboxPolicy`）只落在**写**上：`write_file` 一律先问 `allows_write`；
`exec` 在 local provider 上还要过命令策略 `ExecPolicy::evaluate`（非 `Allow` 即拒）。
docker / daytona 的 `exec` **不**拿策略当闸门 —— 容器/远端沙箱本身就是边界，
在容器里逐条比对命令前缀只会让"容器内跑 bash"变得不可用（策略要拦的是
"要不要给这个 workspace 一台容器"，那是控制面的事）。

`ExecServer` 保持薄，**故意没有** `open_stream`：我们还没有"跑一整个回合的
line 协议进程"的需求（那是 harness 进容器之后的事，见 ADR 0010/0011）。
真需要时按能力 trait 加，不要塞进 `ExecServer`。

### 与 dsalpha 的签名差异

| dsalpha | 我们 | 为什么 |
|---|---|---|
| `exec(command: str)`（shell 字符串） | `exec(ExecRequest{command: Vec<String>})`（argv） | argv 不经过 shell，注入面归零；需要 shell 的调用方显式写 `sh -c` |
| `ExecResult(stdout, stderr, exit_code)` | 多 `duration_ms` 与 `denial` | 超时/拒绝要能解释；`denial` 走审批升级（`roostbot_policy::classify`） |
| 状态 7 个（含 `stopping/archiving/error`） | 5 个（`Starting/Ready/Stopped/Archived/Gone`） | 中间态对控制面没有决策价值，只留"能不能用/要不要重建" |
| `classify_error` 返回 4 类（含 `PATH_ABSENT`） | 5 类（`Transient/Gone/HostUnavailable/HostLost/Fatal`） | `PATH_ABSENT` 是文件层，不属于机器层；`Fatal` 是"别重试，找人" |
| provider 有 `create/get/close/metrics_since` | `create` 幂等（含"唤醒"）+ `exec_server` | 重连不需要单独方法：`SandboxHandle{id, kind}` 就够，`exec_server` 懒取 toolbox 地址；连接池归 reqwest |

---

## 2. docker：CLI，不是 socket

`crates/roostbot-sandbox/src/docker.rs`。

用 `docker` CLI（`tokio::process`），不用 bollard / docker socket：

- 运维可复现：出事时人手能跑**同一条**命令；
- 少一层 API 版本协商；
- 我们只用 6 个动词：`run / exec / inspect / stop / kill / rm`。

### 命令构造是纯函数

`create_args` / `exec_args` / `read_file_args` / `write_file_args` / `list_dir_args` /
`*_args` 全是纯函数，不碰 daemon，因此参数顺序与注入防护可以离网单测。

`docker run` 的参数顺序是**契约**（单测钉住）：

```
run -d --name <name> --label roostbot.workspace_id=<id>
    [--cpus <n>] [--memory <mb>m]
    [-e K=V ...]          # 按 spec 顺序
    [-v host:container ...]
    <image> sleep infinity
```

几个刻意的决定：

| 决定 | 理由 |
|---|---|
| 名字 `roostbot-ws-<workspace_id 前 12 个安全字符>` | 由工作区派生 → `create` 幂等（同名复用/重启/重建） |
| **不用 `--rm`** | `stop` 必须可恢复（`docker stop` + `start`）；`--rm` 会让 stop 连文件一起删。销毁走 `remove` |
| 入口固定 `sleep infinity` | 骨架阶段容器只是执行宿主；将来 runner 进容器时改成镜像 CMD（`SandboxSpec` 加 `command`） |
| `exec -i [-w cwd] [-e K=V] <name> <argv...>` | argv 逐个元素传，**不拼 shell**；`-w` 的值只作为 `-w` 的取值 |
| 超时后 `docker kill` | `docker exec` 没有孤儿回收；杀掉容器是唯一能保证命令真停的手段（容器可重建，文件在挂载上） |
| 文件写用 `sh -c 'cat > "$1"' roostbot <path>` + stdin | 路径是 `$1`，不拼进脚本 → 空格/引号/`$()` 都只是字面量 |
| `find -printf '%y\t%s\t%p'` 而不是解析 `ls -l` | 固定列、能区分文件与目录 |
| `archive` / `set_auto_stop` 明确报错 | docker 没有这两个动作（dsalpha `docker.py:518` 也是 raise）。静默成功会让控制面误以为有兜底 |

### 集成测试怎么 gate

两道闸：

```rust
#[tokio::test]
#[ignore = "需要 docker daemon（ROOSTBOT_TEST_DOCKER=1 cargo test -- --ignored）"]
async fn docker_daemon_smoke() {
    if std::env::var("ROOSTBOT_TEST_DOCKER").ok().as_deref() != Some("1") { return; }
    ...
}
```

- `cargo test` 默认**跳过**（`#[ignore]`），不会碰宿主的容器；
- 即便 `cargo test -- --ignored`，还要显式 `ROOSTBOT_TEST_DOCKER=1` 才真的跑 ——
  防止 CI 上"顺手跑了全部 ignored"把机器上的 docker 占满。
- 不跑 `scripts/pg-smoke.sh`（会抢端口/容器）。

---

## 3. daytona：纯 reqwest，端点抄自 Python SDK

`crates/roostbot-sandbox/src/daytona.rs`。

**Rust 没有 Daytona SDK**（crates.io 搜不到），所以端点、请求体、鉴权头全部照
Python SDK 源码抄。SDK 版本 **0.210.0**，路径
`/Users/hjx/dsalpha/.venv/lib/python3.13/site-packages/`（生成式客户端）。

### 两套 base URL

| 用途 | 地址 | 出处 |
|---|---|---|
| 控制面 | `https://app.daytona.io/api`（`ROOSTBOT_DAYTONA_BASE_URL` 可覆盖） | `daytona/_sync/daytona.py:142` |
| toolbox | `{toolboxProxyUrl}/{sandboxId}/...` | `daytona/internal/toolbox_api_client_proxy.py:71-76`（资源路径前拼 `/{sandboxId}`）、`daytona/_sync/sandbox.py:213-215`（取一次并缓存） |

鉴权两边一样：`Authorization: Bearer <api_key>`
（`daytona/_sync/daytona.py:199`；toolbox 客户端复制同一份 default_headers，见 `:805`）。
DSalpha 走 SDK 对象方法，我们直接发 HTTP，**响应解析也归我们**。

### 端点清单（全部标在代码注释里）

| 动作 | 方法 + 路径 | SDK 出处 |
|---|---|---|
| 创建 | `POST /sandbox` | `daytona_api_client/api/sandbox_api.py:895-896` |
| 查状态 / 元数据 | `GET /sandbox/{sandboxIdOrName}` | `sandbox_api.py:4056-4057` |
| 销毁 | `DELETE /sandbox/{sandboxIdOrName}` | `sandbox_api.py:1762-1763` |
| 停机 | `POST /sandbox/{id}/stop` | `sandbox_api.py:12848-12849` |
| 启动 | `POST /sandbox/{id}/start` | `sandbox_api.py:12557-12558` |
| 归档 | `POST /sandbox/{id}/archive` | `sandbox_api.py:328-329` |
| 自动停机 | `POST /sandbox/{id}/autostop/{interval}` | `sandbox_api.py:11991-11992` |
| toolbox 地址 | `GET /sandbox/{id}/toolbox-proxy-url` → `{url}` | `sandbox_api.py:7442-7443` |
| 执行 | `POST {toolbox}/{id}/process/execute` | `daytona_toolbox_api_client/api/process_api.py:1962-1963` |
| 读文件 | `GET {toolbox}/{id}/files/download?path=` | `daytona_toolbox_api_client/api/file_system_api.py:871-872` |
| 写文件 | `POST {toolbox}/{id}/files/upload-v2?path=`（multipart 字段 `file`） | `file_system_api.py:3461-3462` |
| 列目录 | `GET {toolbox}/{id}/files?path=&depth=1` | `file_system_api.py:1997-1998` |

### create 幂等 + 唤醒（`stop` 的"可恢复"落点）

trait 里没有单独的 `start`/`resume` 动词（签名是任务书钉死的），所以恢复语义由
`create` 承担：先按**名字**查（`GET /sandbox/{sandboxIdOrName}`，同名规则与 docker 一致：
`roostbot-ws-<workspace_id 前 12>`）：

| 查到 | 动作 |
|---|---|
| 404 | 正常 `POST /sandbox` 新建 |
| `started` | 直接复用 |
| `stopped` / `paused` / `archived` | `POST /sandbox/{id}/start`（归档的会走 restore → restoring）再等就绪 |
| `starting` / `restoring` | 等就绪 |
| `destroyed` / `error` | 名字可复用，新建 |

于是"一个 workspace 一个沙箱"是**可重入**的：回合结束 → `stop` → 下个回合 `create` 叫醒，
文件还在（与 docker 的"同名容器复用"是同一套语义）。

### 字段与语义

- `CreateSandbox`（`daytona_api_client/models/create_sandbox.py:37-54`）：
  `snapshot`、`env`、`name`、`labels`、`cpu`（**整数核**）、`memory`（**GB 整数**）、
  `autoStopInterval`（分钟）。
  → `cpus: 1.5` 走 `ceil()` 成 2；`memory_mb: 1536` 走 `div_ceil(1024)` 成 2 GB。
  **带 `snapshot` 时不发 `cpu` / `memory`**（#145）：Daytona v0.148.0 的
  `sandbox.controller.ts:281-291` 在没有 `buildInfo` 时拒绝任何 cpu/gpu/memory/disk；
  tier 资源烘进 snapshot。两个字段只在最终没有 snapshot 时出现。
- 网络白名单：`domainAllowList` / `networkAllowList`（**逗号分隔字符串**），只有部分
  Daytona 计划允许，见 §14（issue #156）。
- 状态：`SandboxState` 有 25 个值（`models/sandbox_state.py:29-52`），
  我们映射到 5 个；没见过的值按 `Gone`（宁可重建）。
- 执行响应：`ExecuteResponse{exitCode?, result}`（`daytona_toolbox_api_client/models/execute_response.py:32-33`）。
  **Daytona 不分开 stdout/stderr**，`result` 是两条流合并的输出
  （dsalpha `daytona_runtime.py:184-195` 也是这么处理的）。缺 `exitCode` 视为 0。
  若将来 API 补了 `stderr` 字段，解析器会用上。
- 执行是 **shell 字符串**（`ExecuteRequest.command`），所以 `shell_join` 把 argv 逐个
  单引号引用后拼起来：容器里的 shell 重新解析得到的 argv 与 `ExecRequest.command`
  完全一致。直接 `join(" ")` 等于把 argv 语义降级成 shell 字符串，是注入面。

### 错误映射

`classify_failure(status, message)`（`daytona.rs`，单测覆盖）：

| 输入 | 结果 | dsalpha 对应 |
|---|---|---|
| 404 | `Gone` | `daytona.py:263` |
| 429 / 5xx | `Transient` | `daytona.py:265` |
| 503 + "host recovers" | `HostUnavailable` | `daytona_secrets.py:67-77` |
| "host refused" / "host lost" | `HostLost` | 任务的映射要求；语义上比 `HostUnavailable` 更重（换一台） |
| 其余 4xx | `Fatal` | — |
| 连不上 / 超时（`reqwest::Error::is_connect/is_timeout`） | `HostUnavailable` | `sandbox_transient` 的判断 |

顺序：**先判 404**（"不存在"最确定），再看宿主措辞，最后看状态码。
`state()` 把 404 翻成 `Ok(Gone)`（机器不存在是状态，不是错误）；
`stop/archive/remove` 对 404 幂等（重复调用不报错）；
`set_auto_stop`/`metadata`/`exec` 保留错误，让调用方看到 `Gone`。

---

## 4. 为什么 `ExecError` 多了一个变体

原来只有 `Denied / Unavailable / Timeout / PathEscapes`。机器生死不能靠文案判断
（dsalpha 花了两个 helper 在异常链上找 `status`/`code`，正是因为这个），
所以加了一个**带结构化分类**的变体：

```rust
ExecError::Sandbox { kind: SandboxFailureKind, message: String }
```

旧变体的语义与报文完全没动，`match` 旧变体的代码也不受影响（没有 `#[non_exhaustive]`
之外的破坏）。provider 在**构造错误时**就把 HTTP 状态翻成 kind，
`classify_error` 只做兜底（`Timeout → Transient`、`Denied/PathEscapes → Fatal`）。

---

## 5. 从 dsalpha 迁了什么、**明确不迁**什么

### 迁了

| dsalpha | 我们 |
|---|---|
| docker provider（1140 行，docker SDK） | `docker.rs`（CLI + 纯函数 argv，约 600 行含测试） |
| daytona provider + runtime（974 行，SDK） | `daytona.rs`（reqwest + 手写解析） |
| `SandboxFailureKind` 的四类语义 | `SandboxFailureKind`（+`Fatal`） |
| `RuntimeState` | `SandboxState`（7 → 5） |
| 本地执行（dsalpha 没有独立 local provider） | `local.rs`，默认 `Denied`，`ROOSTBOT_ALLOW_LOCAL_EXEC=1` 才开 |
| provider 选择（`_providers.py` 的 kind → 实现） | `ProviderRegistry::from_settings`（配置 `provider: daytona`） |

### 明确不做（不是"以后顺手加"，是**不做**）

| 能力 | dsalpha 位置 | 为什么不做 |
|---|---|---|
| 桌面 / RFB / novnc | `docker.py:485-515`、`daytona_runtime.py:323-345`、`desktop_ports.py` | 前端契约里没有远端桌面；要做得先有前端与一条二进制流协议 |
| 浏览器（browser_runtime/） | `sandbox/browser_runtime/` | 属于 harness 能力，不是机器生命周期 |
| preview URL / 端口代理 | `docker.py:349-460`、`daytona_runtime.py:353-377`、`preview_probe.py` | 我们的事件走控制面 SSE，不需要让用户直连容器端口 |
| 磁盘 / CPU / 内存指标 | `_metrics.py`、`providers/daytona.py:195-214` | 计费在控制面按回合记账（ADR 0010）；telemetry 后端是另一个系统 |
| 后台会话（session） | `runtime.py:529-563`、`_exec_sessions.py` | 回合内长任务用 `open_stream`（将来）或 runner 自己的 job，不需要 provider 会话 |
| snapshot 编排 / 镜像配方 | `providers/_image_recipe.py`、`daytona.py:269-554` | 镜像构建是 CI 的事；`SandboxSpec.image` 已经是构建产物 |
| 平台密钥 / secret 挂载 | `platform_secrets.py`、`daytona_secrets.py` | 与 ADR 0011 "key 不进容器"冲突；密钥走控制面代理 |
| livefs 挂载 / `If-Match` CAS | `livefs_mount.py`、`wsfiles_transfer_runtime.py` | 是 A 拓扑（loop 在 worker、文件在远端）的补丁；我们选 C 拓扑（同容器），整类问题消失 |
| tier 分档（`_tiers.py`） | `_providers.py` 的一半 | 计费模型还没定；现在 `SandboxSpec.cpus/memory_mb` 直接表达 |

---

## 6. P2 / P3

### P2：e2b（`SandboxProviderKind::E2b`，注册表里明确 `NotImplemented`）

难点：

1. **Rust 没有官方 e2b SDK**，与 daytona 一样要抄端点；但 e2b 的 exec 走
   **envd 的 HTTP/2 + gRPC 风格**接口（`_e2b_stream.py` 用 protobuf），不是纯 REST，
   `reqwest` 要手写 protobuf 帧，比 daytona 贵一个量级。
2. **文件传输分层**：`upload`/`download` 与 filesystem 走两套 API。
3. e2b 的 sandbox 有 TTL 上限（`holds_always_on = False`），控制面要能表达
   "这个后端不能常驻"。
4. dsalpha 的 e2b 实现里有一堆"模板旧了就没磁盘指标"的兼容分支 —— 我们不做指标，
   这块可以整段丢掉，是少有的"减法迁移"。

### P3：ssh（用户自带机器）

难点：

1. **不是我们拥有的机器**：`remove` 不能真删（`recreatable = False` 在 dsalpha 里），
   `archive`/`set_auto_stop` 无意义，`state` 只能是"连得上/连不上"。
2. **凭据**：私钥/agent 转发/known_hosts。必须走控制面的 secret 存储，
   不能落进配置。
3. **文件传输没有 REST**：要么 tar over `exec`（dsalpha `_ssh_transport.py` 的做法），
   要么 SFTP（多一个依赖）。前者复用 `ExecServer::exec` 的"无 shell 注入"，
   但大文件要分块。
4. **信任边界**：dsalpha 用 `trusted_host()` 区分"部署持有的机器"与"用户自己加的机器"，
   MCP env / bot 凭据不能下发到后者。我们的 `SandboxSpec` 目前没有这个维度，
   加 ssh 时要先补。

### 顺带记一笔：kubernetes

`execution-placement.md` 把 k8s 列进"计算提供者"。真要做时，`SandboxProvider`
的语义（create/stop/archive）映射到 Pod/PVC 并不直：`archive` 对应
"删 Pod 留 PVC"，`stop` 对应 scale 到 0 —— 值得单独一篇 ADR，不要硬塞。

---

## 7. 遗留问题（需要 Lead 决策）

1. **`--rm` 与"stop 可恢复"冲突**：任务书写的是 `docker run -d --rm ...`，
   但 `--rm` 让 `stop` 直接销毁容器，违反 `stop` 的"可恢复"语义。当前实现
   **不用 `--rm`**，销毁走 `remove`。若 Lead 确认 docker 上不需要"停止后恢复"
   （每次从挂载重建），可以改回 `--rm` 并让 `stop` 语义等于 `remove`。
2. **镜像入口**：当前固定 `sleep infinity`。runner 进容器后必须改成镜像 CMD
   （`SandboxSpec` 加 `command`/`entrypoint`），否则会覆盖镜像想跑的东西。
3. **`ExecError` 新增 `Sandbox` 变体**：见 §4。若不允许动 `roostbot-exec` 的公开
   enum，退化方案是"每个 provider 自带错误类型 + `From`"，但 trait 签名里的
   `ExecError` 就装不下分类了。
4. **`local` 的 `PATH` 兜底**：`ExecRequest.env` 约定"不继承父进程环境"，
   但 local provider 连 `PATH` 都不给就一个程序都找不到。当前只补 `PATH`，
   其余清空。若认为这违反契约，可以在 `ExecRequest` 上加显式的
   `inherit_env: bool`。
5. **trait 里没有 `start`/`resume`**：`stop` 的契约写的是"可恢复"，但签名里没有恢复动词。
   当前实现把恢复放进 `create`（docker 复用/重启同名容器，daytona 先按名字查再
   `POST /start`）。如果 Lead 认为"恢复"该是显式动作（控制面要能区分"重建"与"唤醒"），
   就得给 `SandboxProvider` 加第 9 个方法 `resume(&handle)`。
6. **daytona 的重连**：dsalpha 有 `provider.get(sandbox_id)`；我们让
   `exec_server(handle)` 承担（懒取 toolbox 地址，第一次 exec 时取）。
   需要确认控制面只持久化 `SandboxHandle`（id + kind）就够。

---

## 8. 批次 10 的接线（`run_command` + 6 条控制面接口）

provider 层不动，这一节记录**谁在调它、取舍是什么**。代码：
`crates/roostbot-tools/src/exec.rs`、`crates/roostbot-api/src/{sandbox,command_jobs}.rs`、
`crates/roostbot-api/src/routes/sandbox.rs`、`apps/worker`。

### 8.1 开关：`ROOSTBOT_SANDBOX_PROVIDER`

- **空白 = 没有执行面**：6 条 `sandbox/*` 接口统一 503 `sandbox_not_configured`，
  `run_command` **不注册**（不要给模型一个必然失败的工具）。
- 非空 = 名字（`docker` / `daytona` / `local`），与 `SandboxSettings` 同一套解析；
  配错名字不静默回退 docker（`ProviderRegistry` 报错 → 执行面关闭 + error 日志）。
- `local` 还有第二道闸 `ROOSTBOT_ALLOW_LOCAL_EXEC=1`（`LocalProvider` 自己拒绝）。

### 8.2 工作区 → 机器 → 执行器

`SandboxProvider` 加了一个纯函数式方法 `handle_for(workspace_id)`（与 `create` 的命名
规则一致），于是**不先起机器也能查状态 / 停机 / 要预览地址**，不需要为批次 10 建
`sandboxes` 表（表留到批次 11 与 computers 合并）。

`AppState` 三块：`sandbox`（控制面）、`exec`（注入的执行器，测试/local）、
`command_jobs`（交棒账本，有数据库才有）。回合里的 `run_command` 在 `spawn_run`
里解析：注入了 `exec` 就用它，否则 `provider.create(工作区 spec)` → `exec_server(handle)`。
容器把工作区根目录挂到 `/workspace`，命令默认在那里跑。

### 8.3 `run_command`

- 收 **shell 字符串**，执行 argv 固定 `["/bin/bash", "-lc", <command>]`
  （`ExecRequest` 是 argv，见 §1 的签名差异表）。
- `ExecPolicy::evaluate` 用的就是这条 argv：`Forbidden` → 拒绝；`Prompt` →
  `ToolError::NeedsApproval`（**不执行**）。
  但 `run_command` 在 `ROOSTBOT_GUARDED_TOOLS` 默认集合里，`ApprovalGate` 已经在
  `before_tool` 问过人，所以工具用 `with_prompt_preapproved()` 声明这一点——
  否则 `ls -la | head` 这种正常命令会出现"问完又反悔"。
- **mount_guard**：命令字符串含 `.agents/`（或 `.agents\`）直接拒绝，提示改用
  文件工具。**这是防误写，不是安全边界**：`base64 -d | sh`、`cd .agents && …`、
  变量拼路径都能绕过。真正的边界是"容器里没有 `.agents` 的宿主路径"+ 审批。
- 交棒：见 ADR 0014。`command_jobs(id, thread_id, run_id, turn_id, command,
  wait_secs, status, exit_code, stdout_tail, stderr_tail, started_at, ended_at,
  notified_at)`；watcher 是 worker 的 `command_job_watch`（每 5s 自排）。

### 8.4 6 条接口

| 接口 | 行为 | provider 不支持时 |
|---|---|---|
| `POST /workspaces/{id}/start` | `create`（幂等：复用/唤醒） | — |
| `POST /workspaces/{id}/stop` | `stop`（幂等：不存在也算停好）；**不**先 create | — |
| `GET …/sandbox/stats` | `{state, provider, uptime_ms}`（uptime 从 metadata 的 `created_at` 算，读不到报 0） | — |
| `POST …/sandbox/packages` | `["pip","install","--",…]` / `["npm","install","--",…]`，包名先过字符白名单 | — |
| `POST …/sandbox/preview-url` | `{url, expires_at}` | **501 `preview_unsupported`** |
| `POST …/sandbox/preview-health` | TCP 连接延迟 `{ok, latency_ms}` | **501 `preview_unsupported`** |

预览是**能力 trait** `PreviewProvider`（`SandboxProvider::preview()` 默认 `None`），
不撑大主接口：

- **docker**：只认 `NetworkSettings.Ports` / `HostConfig.PortBindings` 里**已发布**的
  端口，回 `http://127.0.0.1:<宿主端口>`。`create_args` 不发布端口（本批不做 preview
  端口代理），所以默认就是 501 —— 不伪造 URL。
- **daytona**：显式不实现（Python SDK 的 `get_preview_url` 没有抄写目标），回 501。
- **local**：宿主端口是用户自己的进程，不是沙箱的，回 501。

**agent 侧入口 `get_preview_url(port, command, title?, path?)`（#184）** 走的是同一条
能力链，只是发起方从 HTTP 前端变成模型：工具里没有 HTTP 客户端，靠
`AgentToolDeps` 注入的 `PreviewService` 回到 `roostbot-api`，后者调
`control::require` → `provider.preview()` → `handle_for` →
`PreviewProvider::preview_url`，与 `POST …/sandbox/preview-url` 共用同一份解析逻辑
（两处不各写一遍）。`Ok(None)` / 没有 provider 时工具返回普通工具错误
`preview URLs are not supported in this deployment`，并把 `preview_url` 制品事件的
载荷照常发出去（`{type, port, title, command, path?}`）——前端据此知道"面板该显示
哪个端口"，而不是显示一个假 URL。工具**不启动** `command`：进程由
`run_command` 负责，`command` 只是回显给用户看"这个面板跑的是什么"。
没有 `PreviewService` 的部署（例如未配 `ROOSTBOT_SANDBOX_PROVIDER`）根本不注册
这个工具，模型不会看到一个必然失败的工具。

`packages` 也过 `ExecPolicy`：`Forbidden` → 403 `exec_forbidden`；`Prompt` 视为放行——
**HTTP 请求本身就是已登录用户的显式动作**（前端点了"安装"），与 agent 自己发起的
`run_command`（走 `ApprovalGate`）不同。如果 Lead 要求这条也弹审批框，需要把
`DbApprovalBroker` 接进 handler 并接受同步等待 300s。

### 8.5 已知取舍

1. **进程重启丢等待器**：交棒行会停在 `running`，watcher 只回写一次"仍在运行"提醒，
   不猜终态（ADR 0014 决策 5）。
2. **`items.run_id` 外键**：watcher 用 job 行里的 `run_id` upsert item；run 行已存在
   （`thread.begin_run` 写入，回合结束不回删）。
3. **`AppState.exec` 是单进程执行器**：`ExecRequest` 没有 workspace 字段，一个全局
   执行器无法在多工作区之间路由，所以 docker/daytona 的回合走"每回合解析"。

---

## 9. 宿主路径与沙箱路径（issue #32）

### 问题

docker 把宿主工作区 **bind mount** 到容器的 `/workspace`：宿主路径与容器路径
是同一份文件。Daytona 是**远端容器**，里面没有 `/tmp/roostbot-.../workspaces/...`
这类宿主目录。把宿主路径直接作为 toolbox `process/execute` 的 `cwd` 会得到：

```
fork/exec /usr/bin/bash: no such file or directory
```

即使 `uname -a` 本身能跑，因为失败发生在启动 shell 之前的 `chdir`。

### 约定

| provider | 工作区在沙箱里的根 | cwd 口径 |
|---|---|---|
| local | 宿主路径 | 宿主路径 |
| docker | bind mount 的 `/workspace` | `/workspace` |
| daytona | `ROOSTBOT_DAYTONA_ROOT`（默认 `/home/workspace`）下按工作区目录名分层：`/home/workspace/<dir>` | 映射后的沙箱路径 |

映射是**纯函数**（`roostbot_exec::map_workspace_path`）：宿主根之下 → 沙箱根之下；
工作区之外的宿主路径（工具临时文件等）不映射。两个 trait 都加了默认方法
`map_path(host) -> Option<String>`（默认 `None` = 不映射，docker/local 不变），
daytona 覆盖它。

### 工作区同步（只做上行）

`DaytonaProvider::create` 等待沙箱 Ready 后，把 `SandboxSpec.mounts[0].0`
（宿主工作区根）的目录树上传到 `/home/workspace/<dir>`：

- 端点：toolbox `POST /files/bulk-upload`（multipart `files[i].path` /
  `files[i].file`，与 Python SDK `DaytonaSandboxFs.upload_files` 的字段一致；
  逐文件版本是 `upload-v2`）；
- 跳过 `.git` / `node_modules` / `target` / `.agents`；
- 跳过大于 8 MiB 的单个文件，单次同步上限 2000 个文件 / 64 MiB；
- 二进制按原字节上传；
- **已初始化的沙箱在复用/唤醒（含控制面重启后的第一次 `create`）时不重传**
  （issue #174）：否则会用宿主旧副本覆盖沙箱里新写的内容。只有**未完成初始化**的
  沙箱（有 `seed-pending` 标记、或没有任何标记且工作区为空）才会补种——补种是恢复
  中断的初始化，不是常规的宿主修改同步；
- **初始化状态持久化在沙箱里**（issue #174 第 2/3 轮评审）：开始上传前写
  `.roostbot/.seed-<sandbox-id>-pending`，完整成功后写 `.roostbot/.seed-<id>-done`；
  复用沙箱时先看 `done`，没有则看 `pending`/根目录是否为空，只有明确"没种完/
  空的"才补种。路径带 sandbox id 是为了与用户工作区隔离（宿主种子不可能预置同名
  文件）。这样控制面重启、上传失败且销毁失败、create 后崩溃都不会把空/半成品
  沙箱当权威。
- **签名 + 30s TTL 同步缓存**（issue #215，ADR 0041）：缓存写在沙箱
  `.roostbot/.asset-sync-<sandbox-id>.json`（`workspace_id / signature /
  synced_at_ms / files`）。签名 = SHA-256(工作区 id + 排序后的 env + 上传清单的
  路径/大小/mtime)。已初始化沙箱再次 `create` 时，签名一致且 TTL 内直接跳过
  （日志 `cached`）；否则只补宿主侧新增、缓存里没有的文件，**不覆盖**沙箱已有文件。
  并发 `create` 靠按 sandbox id 的锁 + `done` 标记去重。
- 种子上传失败会**销毁刚建的沙箱**（best effort）并把错误上报；销毁失败也不要紧，
  `pending` 标记会让下次 `create` 继续补种。
- 超过种子上限（单文件 8 MiB / 2000 个文件 / 64 MiB）的文件**不会被静默丢弃**：
  逐条（最多 2000 条，超出部分给汇总行）写进沙箱 `.roostbot/.seed-<id>-skipped.txt` 并记
  error 日志；读不到的目录/文件也逐条记入清单，清单都写不下去时种子按失败处理、
  不写 `done`。这些文件在沙箱权威下
  仍不可见（宿主副本还在），完整迁移要等流式上传，见 §15「已知限制」。

如果映射后的 `cwd` / 写文件的父目录在沙箱里还不存在，执行器先发一次
`mkdir -p -- <dir>`（同一目录只发一次），再发真正的命令。

### 文件工具

daytona 回合里，`read_file` / `write_file` / `edit_file` / `grep` / `list_dir` 的
默认后端从宿主 `LocalFs` 换成 `roostbot_tools::SandboxFs`：相对路径先做与 `cwd`
**同一个**映射，再走 [`ExecServer`] 的 `read_file` / `write_file` / `list`。
`edit_file` / `grep` 的算法是 `FileSystem` trait 的默认方法，`SandboxFs` 只覆盖
`read_whole_file`，所以匹配、glob、截断规则与本地完全一致（见
`docs/design/file-tools.md`）。`.agents/*` 挂载点仍指向宿主（记忆/技能是控制面的
数据，不进沙箱）。docker / local 不变。

**HTTP 文件面用同一个默认后端**（issue #174，见 §15）：文件面板的列表 / 读 /
写 / 删 / 单次上传与回合文件工具共用 `workspace_composite_fs` 选出的
`SandboxFs`，所以"agent 刚写的文件"在面板里立刻可见，用户通过 HTTP 上传的文件
下一回合也读得到。

### 已知限制

1. **只做上行，不做回传**：回合结束不把沙箱里的新文件下载回宿主（TODO：
   `/files/bulk-download` + 冲突策略）。因此 HTTP 文件面 / 制品 / PTC 产物对比
   暂时看不到 agent 在 daytona 沙箱里新写的文件。
2. **`execute_code`（PTC）** 的 `code.py` / SDK / `sitecustomize.py` / `MPLCONFIGDIR`
   已经经执行面（`ExecServer::write_file`）写成沙箱路径，与 argv 用同一份映射
   （issue #158）；远端 v1 不返回产物清单（见 `docs/contracts/ptc.md` §6.1）。
3. 同步是"尽力而为的快照"，不是双向同步：宿主在回合中改文件不会实时进沙箱。
   已初始化沙箱只补新增文件（签名 / TTL 失效时），不覆盖已有文件；宿主对已有
   文件的修改要等显式导出 / 双向同步方案。
4. 工作区目录名会做安全字符替换（`a b` → `a_b`）；同一沙箱只装一个工作区，
   不会撞名。

### 配置

| 变量 | 默认 | 作用 |
|---|---|---|
| `ROOSTBOT_DAYTONA_ROOT` | `/home/workspace` | 沙箱里工作区的根目录（映射目标与上传落点） |

### 离网验证

`crates/roostbot-sandbox/src/daytona.rs` 的测试用 `fake_http` 起假 toolbox，
断言 cwd 映射、拒绝工作区外路径、上传文件列表（含二进制与跳过规则）、
与 `files/download` / `upload-v2` 的路径映射；`roostbot-tools` 的
`fs::sandbox` 测试断言 `write_file report.md` 实际调用的是
`/home/workspace/<dir>/report.md`。

## 10. 沙箱镜像（issue #96 / #184）

镜像定义在 `deploy/sandbox/Dockerfile`，Docker provider 与 Daytona snapshot 共用：

- `ubuntu:24.04` + Python 3.12 venv（pandas/numpy/scipy/sklearn/matplotlib/plotly/
  yfinance/openpyxl/python-docx/pypdf/bs4/lxml **+ #184 的
  python-pptx/pillow/reportlab/pdfplumber/ironcalc**）+ Node 24 + Playwright 1.64/Chromium
  + npm 全局 `pptxgenjs` / `docx`。
- 桌面栈：Xvfb / xfce4 / x11vnc / noVNC / websockify / scrot（供 #94）。
- **Office 工具链（#184）**：LibreOffice core + writer/calc/impress/draw、poppler-utils、
  pandoc、qpdf。交付技能的 `render.py` 走 `soffice --headless --convert-to pdf` +
  `pdftoppm`，`xlsx/scripts/recalc.py` 优先 `ironcalc`、缺了才退回 `soffice`。
  #96 曾把 libreoffice 记成非目标，翻案理由与代价见
  `docs/adr/0033-sandbox-office-toolchain-and-skill-attachments.md`。
- 用户 `workspace`，`WORKDIR=/home/workspace`；**不装 docker engine**。
- Chrome 策略屏蔽云 metadata 与本机 agent 端口，禁用 WebRTC 非代理 UDP。
- 归属声明见 `deploy/sandbox/NOTICE`（LangAlpha / Apache-2.0）。

CI：`.github/workflows/sandbox-image.yml`。PR 构建 amd64 并跑镜像内冒烟；
main/手动 push `ghcr.io/roost-infra/roostbot-sandbox:{sha,latest}` 后再冒烟一次。
Daytona snapshot 由 `deploy/sandbox/daytona-snapshot.sh` 创建（按镜像摘要命名）。

### 挂载点

新镜像工作区在 `/home/workspace`；`ROOSTBOT_DOCKER_WORKSPACE_MOUNT` 可覆盖，
默认 `/workspace`（兼容旧部署）。控制面建 spec 与 `run_command` 的默认 cwd
读同一个变量（`roostbot_tools::workspace_mount_from_env`）。

### 镜像大小与冷启动

| 指标 | v0（公共镜像） | v1（#96 recipe） | v2（#184 + Office） |
|---|---|---|---|
| 镜像体积（未压缩） | 未测 | 未测 | **1834 MiB**（1923565136 B，`docker image inspect`，CI 实测） |
| 冷启动（docker run → ready） | 未测 | 待 CI 首次构建后记录 | 同 v1（`CMD` 仍是 `sleep infinity`，Office 不常驻）；首次 `soffice` 调用多 1–3 s |
| Daytona snapshot 创建耗时 | 未测 | 待有账号环境记录 | 随体积线性增加，待有账号环境记录 |

v2 的 1834 MiB 是 `sandbox-image` job 在 PR #227 上打出来的实测值
（`.github/workflows/sandbox-image.yml` 的 "Image size" 步骤写进 step summary）。
v1（#96）当初没有记录体积，所以**增量只能从构建日志反推**：加进来的 apt 层
（LibreOffice core/common/writer/calc/impress/draw + 四种字体）在安装时声明
"After this operation, 1785 MB of additional disk space will be used"，venv 那一层
多 72.4 MB，npm 两个全局包是十几 MB 量级——都是**安装体积**，落到镜像里会更小
（共享依赖去重 + 压缩）。要拿到精确增量，需要在 v1 上再跑一次同样的 job。

本机没有 docker daemon / Daytona 凭据，冷启动与 snapshot 耗时**仍未实测**。
详见 ADR 0033。

## 11. dsalpha provider 能力对照（issue #97）

| 能力 | dsalpha | roostbot 现状 | 状态 |
|---|---|---|---|
| snapshot 构建/版本化 | `build_snapshot` + `image_identity` hash + 自动建 | `roostbot-sandbox/src/snapshot.rs`：recipe 规范 JSON 的 SHA-256、`roostbot-<tier>-<hash12>`；REST 建快照脚本在 `deploy/sandbox/daytona-snapshot.sh`（#96） | ✅ P0 |
| tier 资源（cpu/mem/disk） | `resolve_tier` + 一档一 snapshot | `SandboxTier::{standard,performance,max}` + `TierResources`；`ROOSTBOT_DAYTONA_TIER`，显式 snapshot 优先；资源只烘进 snapshot，**不**进 create body（#145：Daytona 无 `buildInfo` 时拒绝 cpu/gpu/memory/disk）；disk 只用于 snapshot recipe | ✅ P0 |
| 桌面预览/传输/心跳 | `desktop_transports=("novnc",)`、`desktop_preview`、`desktop_heartbeat` | `DesktopRuntime::{transports,preview,heartbeat}`：`ROOSTBOT_DAYTONA_DESKTOP_PORT`（默认 6080，空白=关闭）配置了端口才声明 `novnc`；`preview` 走控制面 `GET /sandbox/{id}/ports/{port}/signed-preview-url`（**签名 URL，token 内嵌**，iframe 可直接打开；标准 `preview-url` 需要 `x-daytona-preview-token` 头，浏览器设置不了；toolbox 没有 `/computeruse/preview`；404/501 → `Unavailable`，不伪造 URL）；心跳=status；HTTP 暴露留给 #94 | ✅ P0（provider 层） |
| SSH | `supports_ssh` + `ssh_command` | `roostbot-sandbox/src/ssh.rs`：create/exec/read/write/list；stop/archive/remove/set_auto_stop 明确拒绝 | ✅ 最小闭环（#76） |
| 长命令会话/日志流 | `create_session/session_execute/open_stream` | 单次 exec；长命令由 API 层 `command_jobs` 交棒 | ❌ 501（provider 会话未实现） |
| 二进制下载/流式上传 | `download_file_stream` / `upload_files` | `read_file` 文本；上传在 create 时全量 | ❌ 501（未暴露二进制流） |
| 运行时 env/secrets 更新 | `update_env` / `update_secrets` | env 只在 create 传；密钥走控制面 vault（ADR 0011） | ❌ 501（env 更新未实现） |
| 指标 | `metrics_since`（cpu/mem/disk） | 无 provider 指标；计费在控制面按回合记账（ADR 0010） | ❌ 501（未实现） |
| 错误恢复编排 | `recover_from_error` / host rebuild | 只做失败分类（Gone/Transient/HostUnavailable/HostLost） | 部分：分类 ✅，自动重建 ❌（备份见 #43） |
| 工作区同步 | 增量/按需 | 新沙箱全量 `upload_tree`；已初始化沙箱用签名 + 30s TTL 缓存，失效后只补缺失（ADR 0041，issue #215） | 部分：增量补缺失 ✅，覆盖更新 ❌ |
| proxy_domain / image_prebuilt / fetch_working_dir | runtime 元信息 | metadata 只保留原始 JSON | ❌ 未暴露 |
| reqwest 连接复用 | SDK 连接池 | 共享 `reqwest::Client` + 300s 超时 | ✅ |

配置：`ROOSTBOT_DAYTONA_TIER=standard|performance|max`。未知值告警后忽略；
`ROOSTBOT_DAYTONA_SNAPSHOT` 仍可显式覆盖 tier 派生的 snapshot 名。
桌面端口：`ROOSTBOT_DAYTONA_DESKTOP_PORT`（默认 6080；空白/非法=不启用桌面预览）。

## 12. SSH / 自有机器 provider（issue #76）

`crates/roostbot-sandbox/src/ssh.rs`。最小闭环：不抄 pi 的守护进程，直接用
OpenSSH 客户端在远端跑 shell（与 docker provider 的 create/exec/文件语义对齐）。

### 配置

| 变量 | 默认 | 作用 |
|---|---|---|
| `ROOSTBOT_SSH_HOST` | 空（未配置） | 远端主机；空白 = 不注册 SSH provider |
| `ROOSTBOT_SSH_PORT` | `22` | 端口 |
| `ROOSTBOT_SSH_USER` | 空 | 登录用户 |
| `ROOSTBOT_SSH_KEY_PATH` | 空（ssh-agent/默认密钥） | 私钥路径 |
| `ROOSTBOT_SSH_KNOWN_HOSTS` | OpenSSH 默认 | known_hosts 文件 |
| `ROOSTBOT_SSH_ROOT` | `/home/<user>/roostbot-workspaces`（无 user 时 `/tmp/...`） | 远端工作区根 |
| `ROOSTBOT_SSH_INSECURE` | 关 | **仅测试**：关闭 host key 校验 |

### 路径与文件

- `create` 把 `SandboxSpec.mounts[0].0` 的目录名映射到
  `<ROOSTBOT_SSH_ROOT>/<dir>`，只在远端 `mkdir -p`；重复 create 幂等。
- **不做文件同步**：宿主已有文件不会自动上传，也不会自动下载。远端新写的文件
  控制面读不到（除非走 SSH 的 `read_file`/`list`）。需要同步时显式用文件工具。
- `read_file` / `write_file` / `list` 都走 ssh；`list` 依赖远端 GNU `find`
  （`-printf`），BusyBox 环境需自行提供。

### 能力边界（不假装）

| 能力 | 行为 |
|---|---|
| create / state / exec / read / write / list | ✅ |
| stop / archive / remove | ❌ 返回明确错误：机器归用户所有，不关不删 |
| set_auto_stop | ❌ `Fatal`（不要让控制面以为有空闲兜底） |
| desktop / preview / ssh_command | ❌ `DesktopRuntime` 不注册 SSH；`preview()` 为 `None` → 501 |
| 文件同步 / 增量同步 | ❌ 见上 |

### 安全

- 默认 `BatchMode=yes`（不弹密码、不挂起）、`ConnectTimeout=15`、
  `StrictHostKeyChecking=accept-new`；known_hosts 可指向受控文件。
- 只有 `ROOSTBOT_SSH_INSECURE=1` 才用 `StrictHostKeyChecking=no` +
  `UserKnownHostsFile=/dev/null`（专用测试机；生产禁止）。
- 远端命令逐项 POSIX 引用（argv / env / cwd），不做字符串拼接。
- 私钥路径只进 argv，不读内容、不落日志。

### 测试

`ssh.rs` 的单测用假 `ssh` 脚本覆盖 create/state/exec（stdout/exit code）/
read/write/list 与生命周期拒绝；真实 `ssh localhost` 的端到端在 #74 的
conformance suite 里用 `ROOSTBOT_TEST_SSH=1` 门控。

## 13. Provider conformance suite（issue #74）

`crates/roostbot-sandbox/tests/conformance.rs`：同一套断言语义跑所有 provider。

| 用例 | 断言 |
|---|---|
| create 幂等 | 重复 create 返回同一 handle |
| state | Ready |
| exec | stdout / 非零 exit / cwd / 显式 env |
| 超时 | `sleep 5` + 200ms → `ExecError::Timeout` |
| 文件 | write → read → list |
| 路径逃逸 | 策略型 provider 对工作区外写入返回 `Denied` |
| 能力探测 | `supported_kinds` 含自身；无 preview 就是 `None`（不伪造 URL） |

运行：

```bash
cargo test -p roostbot-sandbox --test conformance                 # CI：fake 必跑
ROOSTBOT_TEST_LOCAL=1 cargo test -p roostbot-sandbox --test conformance -- --ignored local
ROOSTBOT_TEST_DOCKER=1 ROOSTBOT_TEST_DOCKER_IMAGE=alpine:3.20 \
  cargo test -p roostbot-sandbox --test conformance -- --ignored docker
ROOSTBOT_TEST_DAYTONA=1 ROOSTBOT_DAYTONA_API_KEY=... \
  cargo test -p roostbot-sandbox --test conformance -- --ignored daytona
```

SSH provider 已合并（#76），conformance 用例待补；届时复用同一套 `run_case`，
gate 用 `ROOSTBOT_TEST_SSH=1`。

## 14. Daytona 网络策略（issue #156）

Daytona 托管的沙箱**默认只放行白名单域名出网**（组织级 "limited network egress"）。
PTC 的远端回连（`ROOSTBOT_PUBLIC_BASE_URL` → `POST /api/v1/ptc/call`）如果部署在
`*.trycloudflare.com` 这类临时隧道上，第一次 `urlopen` 就会得到
`Connection reset by peer` / `URLError`——而这个域名不在 Daytona 的白名单里。
调用 `POST /api/sandbox/{id}/network-settings` 去补白名单，在受限 tier 上会直接
`400 Network access is restricted…`。

### tier 限制

| 计划 / tier | 能否自定义白名单 | 表现 |
|---|---|---|
| 受限 tier（组织默认 limited egress） | ❌ | 创建时 `POST /sandbox` 带 `domainAllowList` / `networkAllowList` → **400**；`POST /sandbox/{id}/network-settings` 同样 400 |
| 允许自定义出网的计划 | ✅ | `POST /sandbox` 接受两个字段；沙箱按清单放行 |

判断依据是组织计划，不是代码能预判的。因此 provider **不探测、不降级重试**：请求里
配了就发，被拒时把 Daytona 的 400 响应体**原文**写进 `ExecError`
（`daytona HTTP 400: {"message":"Network access is restricted..."}`），让部署方看到
Daytona 自己的措辞。

### allowlist 配置

两个环境变量，逗号分隔，**空白 = 不发送字段**（旧行为：走 Daytona 默认网络策略）：

| 变量 | 请求字段 | 内容 |
|---|---|---|
| `ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST` | `domainAllowList` | 域名，例如 `ptc.example.com,api.example.com` |
| `ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST` | `networkAllowList` | CIDR，例如 `203.0.113.0/24` |

- 值会在读环境变量时归一化（去空白、丢空项，`a.com, b.com` → `a.com,b.com`）；
- 两个字段都是 `Option<String>`（`DaytonaSettings`），最终映射到
  `CreateSandbox.domainAllowList` / `networkAllowList`
  （`daytona_api_client/models/create_sandbox.py:44-45`，两者都是**逗号分隔字符串**，
  不是数组）；
- 白名单只在 `POST /sandbox`（创建）时生效；已经建好的沙箱改不了，改动后要
  `POST /sandbox/{id}/delete` 重建（或等 `create` 复用/重建的既有语义）。

示例（把 trycloudflare 隧道与它的出口网段都放进来）：

```bash
export ROOSTBOT_SANDBOX_PROVIDER=daytona
export ROOSTBOT_DAYTONA_API_KEY=...
export ROOSTBOT_PUBLIC_BASE_URL=https://ptc-xxxx.trycloudflare.com
# 只有计划允许时才配；受限 tier 会在 create 时 400
export ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST=ptc-xxxx.trycloudflare.com
# 可选：域名解析到的出口网段
# export ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST=203.0.113.0/24
```

安全边界：白名单是**部署级**开关，配什么就放什么。只放 PTC 回连域名，不要为了省事
配成整个公网；临时隧道域名每次重建都会变，重建沙箱后要同步更新。

### 本地开发：用 local / docker，不要开公网回连

本地不需要（也不应该）配 Daytona 白名单：

- `ROOSTBOT_SANDBOX_PROVIDER=local`（`ROOSTBOT_ALLOW_LOCAL_EXEC=1`）或 `docker`：
  执行面与控制面同宿主，PTC 回连走**回环桥**（`http://127.0.0.1:<port>/call`），
  不经公网、不受 Daytona 网络策略影响；
- 不要设 `ROOSTBOT_PUBLIC_BASE_URL`：设了就会切到主 HTTP 路由（远端语义），
  本地还多绕一圈公网；反过来，远端 provider（daytona）必须设它，否则本次运行
  直接标记「没有回连通道」（`ROOSTBOT_RPC_REACHABLE=0`，见 `docs/contracts/ptc.md` §7）；
- 需要复现远端问题时再用 `ROOSTBOT_SANDBOX_PROVIDER=daytona` + 白名单，
  或直接用 `fake_http` 的单测（不联网）。

### 错误排查

1. **脚本里 `控制面 RPC 失败: <urlopen error ...>`，后面跟着**
   「远端沙箱可能受 Daytona 网络白名单限制，见 docs/design/sandbox-providers.md」：
   部署配了 `ROOSTBOT_PUBLIC_BASE_URL`，说明这是远端沙箱；`URLError` 十有八九是
   出网被挡。检查隧道域名是否在组织白名单里，以及域名的 TLS/HTTP 是否可达。
   没有这句提示 = 本地 / 同宿主执行面，按普通网络问题查。
2. **`create` 报 `daytona HTTP 400: ...Network access is restricted...`**：
   当前计划不支持自定义白名单。要么换成允许自定义出网的计划，要么改用
   `local` / `docker`（本地开发），或把 PTC 回连地址换成 Daytona 白名单里已有的域名
   （例如自建反向代理到固定域名）。
3. **`Connection reset by peer` / `URLError: [Errno 104]`**：白名单缺域名（DNS 能解析
   但连接被 RST）。注意 `networkAllowList` 是 **CIDR**，写域名不会生效；
   `domainAllowList` 也不做后缀通配，`example.com` 不等于 `*.example.com`（按 Daytona
   文档语义填具体主机名）。
4. **隧道域名变了**：cloudflared quick tunnel 每次重启都换域名。重建沙箱不会更新
   创建时的 allowlist，改 env 后要删掉旧沙箱（`remove`）再 `create`。
5. **验证放行**：在沙箱里跑
   `python3 -c "import urllib.request;print(urllib.request.urlopen('https://<域名>/').status)"`；
   仍然 RST 就是白名单 / 计划问题，不是 PTC 代码问题。

代码与测试：`crates/roostbot-sandbox/src/daytona.rs` 的 `create_body` /
`NetworkAllowlist`（带/不带字段、400 原文上报）、`crates/roostbot-tools/src/code_exec.rs`
的 `_call_control_plane`（`URLError` 提示文案 + 环境变量导出）。

## 15. 工作区权威与 `.agents` 边界（issue #174）

### 结论

远端 provider（当前只有 daytona 有"上行同步 + 路径映射"，见 §9）下，
**沙箱是工作区的唯一权威**：

| 面 | 默认后端 | 说明 |
|---|---|---|
| 回合内文件工具（`read_file` / `write_file` / `edit_file` / `grep` / `list_dir`） | `SandboxFs` | 路径经与 `cwd` 同一套映射 |
| HTTP 文件面：列表 / 读 / 写 / 删 / 单次上传（`/workspaces/{id}/files...`） | `SandboxFs` | 与回合共用同一个 `workspace_composite_fs` 默认后端 |
| `.agents/user`、`.agents/workspace`、`.agents/skills` | 宿主 `CompositeFs` 挂载点 | 记忆/技能是控制面数据，**永不进沙箱** |
| local / docker / 注入执行器（测试、单机） | 宿主 `LocalFs` | 行为不变 |

选择逻辑收敛到两处：`crates/roostbot-api/src/sandbox.rs` 的
`remote_workspace_authority` 判定"沙箱是否持有工作区内容"，
`crates/roostbot-api/src/routes/workspaces.rs` 的 `workspace_default_backend`
据此造默认后端。HTTP 面与回合都调用同一个 `workspace_composite_fs`，不再各自
拼后端——否则又回到"三套视图"（回合写沙箱 / HTTP 读写宿主 / `.agents` 在宿主）。
`create` 的上行同步仍然保留，但只是**新沙箱的冷启动种子**：复用/唤醒已有沙箱
（包括控制面重启后的第一次 `create`）不再上传宿主副本，之后一律以沙箱为准；
宿主目录不再有回合/HTTP 写入的副本（见 §9）。决策记录见
`docs/adr/0030-sandbox-workspace-authority.md`。

### `.agents` 边界（不是路径 bug）

`.agents/*` 一直由宿主 `CompositeFs` 挂载，`attach_workspace` 上传时也跳过
（`UPLOAD_SKIP_DIRS`，`crates/roostbot-sandbox/src/daytona.rs`）。因此在远端
沙箱的 **shell** 里：

```sh
ls .agents          # 被 run_command 拦下并提示用文件工具（不再进入沙箱执行）
```

`run_command` 的 mount_guard 会拒绝带分隔符的 `.agents/**`、**裸引用**
（`ls .agents`、`cd .agents`）以及**绝对/多级路径里的 `.agents` 目录**
（`/home/workspace/.agents`、`$PWD/.agents`），提示"记忆在宿主挂载点，请改用
read_file / write_file / list_dir"。这样模型不会把"沙箱里没有 `.agents`"误读成
"没有记忆"。

记忆/技能不在沙箱文件系统里：要读它们用**文件工具**（`read_file` /
`list_dir`，走 CompositeFs 挂载点）或 HTTP 文件面，不要用 `run_command` 去沙箱
里找。这不是把 `/home/daytona/workspace/home` 多拼了一层——那个映射是对的
（§9）；如果误判成路径拼接 bug 去"修"成同步，会把用户记忆复制进沙箱。

### 已知限制（本 issue 范围之外）

`ExecServer` 目前只有文本 `read_file` / `write_file` / `list`，没有二进制读取、
stat 或流式传输。因此 HTTP 面里**仍直接操作宿主目录**的端点在远端 provider 下
仍以宿主（冷启动种子）为准，沙箱独有/更新过的文件会看不到或看到旧副本：

- `GET /files/download`、`/files/download-url`、`/files/by-token`
  （流式下载 / 签名下载）；
- `POST /files/resolve`（路径解析）；
- `POST /files/uploads/*` 分片上传（大文件）。

**备份 / 恢复**（`/files/backup`、`/files/backup-status`、
`/files/restore-choice`）在远端 provider 下**明确返回 501**
`workspace_backup_unsupported`：它们只扫宿主目录，迁就着返回成功会漏掉只存在于
沙箱的文件（假备份比没有备份更危险，恢复时才发现丢数据）。本地 / docker 行为
不变。

**大于 8 MiB / 超 2000 文件 / 超 64 MiB 的宿主文件**不会进入冷启动种子：切换后
它们在沙箱权威下不可见（宿主副本仍在，不是删除）。种子会把跳过清单写进
`.roostbot/.seed-<id>-skipped.txt` 并记 error 日志；完整迁移需要流式上传（follow-up），
ADR 0030 已把这条列为已知代价。

路线：给 `ExecServer` 增加二进制 / mtime 接口后把下载、分片上传、备份也迁到
沙箱。issue #158（PTC `code.py`）是同一类问题的另一个特例，单独处理。

### 验收方式

- 单测：`crates/roostbot-api/src/conversation.rs` 的
  `turn_file_tools_and_http_file_surface_share_the_sandbox_tree`
  （回合写 → HTTP 面读到；宿主没有；`.agents` 不进沙箱）。
- 契约测试：`apps/server/tests/api_workspace_authority.rs`（假 Daytona
  provider + 内存执行器：HTTP 写/列/读/删/上传都落在沙箱；local 不变）。
- 真机：daytona 下回合写 `probe.txt` → `GET /files` 立即包含；
  `PUT /files/write` → 下一回合 `read_file` 读到；`.agents` 仍走宿主。

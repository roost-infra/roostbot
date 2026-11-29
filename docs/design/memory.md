# 记忆：Codex 与 dsalpha 的做法，以及我们选哪一条

> 读的两份实现：
> - Codex `codex-rs/ext/memories/`（独立扩展 + 专用工具）
> - dsalpha `src/ptc_agent/agent/backends/`（把记忆挂进文件系统）+ `src/server/app/memory.py`（只读浏览 API）

---

## 1. Codex：记忆是一个扩展，配四个专用工具

```text
ext/memories/src/
  backend.rs  extension.rs  local.rs  metrics.rs  prompts.rs  schema.rs  tools.rs
  local/{ad_hoc_note, list, path, read, search}.rs
```

| 工具 | 作用 | 上限 |
|---|---|---|
| `search` | 搜记忆目录 | 200 条 |
| `read` | 读某个文件 | 20 000 token |
| `list` | 列文件 | 2 000 条 |
| `ad_hoc_note` | 写一条临时笔记 | — |

两个细节值得学：

1. **没有向量库**：记忆就是磁盘上的文件，可 grep、可 diff、用户可直接看。
2. **"说明书"本身有预算**：`MEMORY_TOOL_DEVELOPER_INSTRUCTIONS_SUMMARY_TOKEN_LIMIT = 2_500`
   —— 告诉模型"你有记忆可用"那段话不能无限长，否则每回合都白烧 token。

弱点：记忆与对话/工作区是**两套东西**，模型要学一套新工具；用户也看不到里面有什么。

---

## 2. dsalpha：记忆是文件系统的一个挂载点

关键在 `ptc_agent/agent/backends/__init__.py`：

> `CompositeFilesystemBackend` prefix-routes between `SandboxBackend` (default, Daytona-backed)
> and one or more `StoreBackend` instances — the latter wrap a LangGraph `BaseStore` to host
> the cross-workspace memory and memo tiers under `.agents/user/` and `.agents/workspace/`.

也就是说：

```text
agent 的 read / write / glob / grep
        │
        ▼
CompositeFilesystemBackend（按路径前缀路由）
   ├─ 默认 → SandboxBackend（工作区容器里的真实文件）
   ├─ .agents/user/      → StoreBackend(user_memory_namespace(user_id))
   ├─ .agents/workspace/ → StoreBackend(workspace_memory_namespace(user_id, ws_id))
   └─ .agents/memo/      → StoreBackend(memo_namespace(user_id))
```

**三个层级**：

| tier | namespace | 语义 |
|---|---|---|
| user | `(user_id, "memory")` | 跨工作区，属于这个人 |
| workspace | `(user_id, "workspaces", ws_id, "memory")` | 只属于这个工作区 |
| memo | `(user_id, "memos")` | 用户自己上传的资料（PDF 抽取、索引、元数据） |

四个工程细节：

1. **不需要记忆工具**：模型用普通的 `write_file(".agents/user/preferences.md", ...)` 就是在写记忆。
2. **写锁按 namespace**：`namespace_write_lock` / `lock_for_namespace`，避免同一 tier 并发写冲突。
3. **每回合去重**：`RequestScopedStoreCache` 让同一回合内的多次读取只往返一次。
4. **错误是具体的**：`ReadOnlyStoreError`、`StoreContentTooLargeError`、`InvalidStoreKeyError`
   —— 不是笼统的"操作失败"。

安全注意（源码注释自己写的）：

> these closures capture identity at agent-creation time… If an orchestrator ever reuses agent
> instances across requests, memory will cross-pollinate between users.

**身份必须每请求绑定一次**，这是最容易出的越权 bug。

另外它有**只读浏览 API**（`src/server/app/memory.py`）：`GET /api/v1/memory` 与
`.../{key}`，`tier=user|workspace`，用户能看到 agent 记住了什么，但改不了。

---

## 3. 两者对比

| 维度 | Codex | dsalpha |
|---|---|---|
| 存储 | 本地文件 | LangGraph `BaseStore`（KV） |
| 模型怎么用 | **4 个专用工具** | **普通文件工具**（记忆是一个挂载点） |
| 分层 | 单层 | **3 层**：user / workspace / memo |
| 写入 | `ad_hoc_note` | `write_file` + namespace 写锁 |
| 容量控制 | list/search/read 各自上限 + 指令 2 5 00 token | `StoreContentTooLargeError` + key 校验 |
| 用户可见性 | 无 | **只读 API** |
| 学习成本 | 模型要学新工具 | 零（复用 read/write） |
| 越权风险 | 低（工具内校验路径） | 中（身份闭包绑定，复用 agent 就串号） |

---

## 4. 我们选：dsalpha 的挂载模型 + Codex 的预算与错误纪律

理由：

- 我们已经有异步 `FileSystem` trait（`crates/roostbot-tools/src/fs.rs`）与严格路径校验，
  组合出一个 `CompositeFs` 的代价很小；
- 让模型学四个新工具，不如让它用已经会用的 `read_file`/`write_file`；
- 但 Codex 的三条纪律要抄：**容量上限、指令预算、具体错误**。

### v1 形状

```text
工作区根目录
  ├─ （普通文件）
  ├─ .agents/user/       → 用户记忆（跨工作区）
  ├─ .agents/workspace/  → 工作区记忆
  └─ .agents/skills/     → 技能内容（只读；写走 /api/v1/skills）
```

- `CompositeFs { mounts: Vec<(prefix, Arc<dyn FileSystem>)>, default: Arc<dyn FileSystem> }`
  实现现有 `FileSystem` trait：按最长前缀选后端，其余转发；
- v1 记忆后端就是**另一个 `LocalFs`**（根在 `<data_dir>/memory/<user_id>/`），
  将来换成 DB/对象存储只换实现；
- 容量：单条记忆 **256 KiB**，user 层总计 **8 MiB**（超限返回
  `ToolError::QuotaExceeded` → HTTP 413 `memory_full`，而不是静默截断）；
- 只读浏览 API：`GET /api/v1/memory/user[/read]` 与
  `GET /api/v1/memory/workspaces/{workspace_id}[/read]`（批次 8b）。

### 明确不做（v1）

- 向量检索／embedding：文件 + 关键词足够，等有真实检索需求再上；
- memo 层（PDF 抽取、索引重建）：那是独立功能，归批次 8；
- 跨用户共享记忆：先不设计，避免越权面。

### 接线时的三条纪律

1. **身份每请求绑定**（dsalpha 的注释警告）：`CompositeFs` 由 handler 按 principal 构造，
   不允许缓存到 `AppState` 里跨请求复用；
2. **不新建工具**：记忆读写复用 `read_file` / `write_file`，只在提示词里告知路径约定；
3. **写记忆要过策略**：`.agents/**` 的写权限跟工作区 `access` 一致（`read_only` 时禁止写记忆）。

### 落地（批次 8b）

| 关注点 | 落点 |
|---|---|
| 前缀路由 | `crates/roostbot-tools/src/fs/composite.rs`（`CompositeFs` / `Mount` / `FsLimits`） |
| 挂载点装配 | `crates/roostbot-api/src/routes/workspaces.rs::workspace_composite_fs`（**每请求**构造） |
| 记忆根目录 | `crates/roostbot-store/src/memory/mod.rs`（`DiskMemoryStore`，`user_root` / `workspace_root` / `memo_root`） |
| 技能（DB 真相 + 只读投影） | `crates/roostbot-store/src/skill/`、`crates/roostbot-api/src/skills_fs.rs`、迁移 `0013_memory_skills.sql` |
| 容量检查 | `CompositeFs::check_limits`（写挂载点前）；错误 `ToolError::QuotaExceeded` → 413 `memory_full` |
| 写权限检查 | `CompositeFs.writable`（来自 `workspace.access`）；`read_only` 时挂载点写入 → 403 `write_denied` |

四个挂载点：`.agents/user`（带容量）、`.agents/workspace`（带容量）、`.agents/skills`（只读，
从 `SkillStore` 投影为 `<name>/SKILL.md`）；其余路径走默认后端（工作区目录——远端
provider 下这个默认后端是沙箱里的 `SandboxFs`，见
`docs/design/sandbox-providers.md` §15）。

**`.agents` 永远是宿主挂载点**：远端 provider（daytona）下记忆/技能不进沙箱。
`run_command` 的 mount_guard 会拒绝 `.agents` 的引用——带分隔符的 `.agents/**`
和裸引用（`ls .agents`、`cd .agents`）都拒——并提示"记忆在宿主挂载点，请改用
read_file / write_file / list_dir"，所以模型不会在沙箱里得到误导性的"目录不存在"
（这是设计如此，不是路径拼接 bug）。要读记忆用文件工具或 HTTP 文件面（都走
`CompositeFs` 挂载点）。

前缀匹配规则：路径**等于**挂载点或以「挂载点 + `/`」开头才算命中（`.agents/user2` 不命中），
多个命中时**最长前缀优先**；`.agents` 这类挂载点祖先目录由 `CompositeFs` 合成（默认后端的
真实目录项 + 虚拟挂载目录），所以模型 `list_dir(".agents")` 能看到三层。

v1 已知取舍：容量是「先检查再写」，没有跨请求写锁——并发写可能短暂越过总量上限；换成
DB/对象存储时用配额行的 CAS 收紧。技能同样（唯一性是数据库索引，字节配额是应用层尽力而为）。


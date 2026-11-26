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
  └─ .agents/workspace/  → 工作区记忆
```

- `CompositeFs { mounts: Vec<(prefix, Arc<dyn FileSystem>)>, default: Arc<dyn FileSystem> }`
  实现现有 `FileSystem` trait：按最长前缀选后端，其余转发；
- v1 记忆后端就是**另一个 `LocalFs`**（根在 `<data_dir>/memory/<user_id>/`），
  将来换成 DB/对象存储只换实现；
- 容量：单条记忆 **256 KiB**，user 层总计 **8 MiB**（超限返回
  `ToolError::Failed("记忆空间已满 …")`，而不是静默失败）；
- 只读浏览 API 排在批次 2（users 模块）之后，端点 `GET /api/v1/memory`。

### 明确不做（v1）

- 向量检索／embedding：文件 + 关键词足够，等有真实检索需求再上；
- memo 层（PDF 抽取、索引重建）：那是独立功能，归批次 8；
- 跨用户共享记忆：先不设计，避免越权面。

### 接线时的三条纪律

1. **身份每请求绑定**（dsalpha 的注释警告）：`CompositeFs` 由 handler 按 principal 构造，
   不允许缓存到 `AppState` 里跨请求复用；
2. **不新建工具**：记忆读写复用 `read_file` / `write_file`，只在提示词里告知路径约定；
3. **写记忆要过策略**：`.agents/**` 的写权限跟工作区 `access` 一致（`read_only` 时禁止写记忆）。

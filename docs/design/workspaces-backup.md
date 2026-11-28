# 工作区文件备份 / 状态 / 恢复（issue #20）

> 语义照 dsalpha `src/server/services/persistence/backup.py`、
> `src/server/app/workspace_files/crud.py`（`backup` / `backup-status` / `restore-choice`）。
> 本仓库的落点：`crates/roostbot-store/src/blobs/`（字节）、
> `workspace_files` 清单（迁移 `0045_workspace_files.sql`）、
> `crates/roostbot-api/src/workspace_backup.rs`（扫描 / 对账 / 恢复）、
> `crates/roostbot-api/src/routes/files.rs`（三条路由）。
>
> **不用 tar**：每个文件一个 blob，按 sha256 去重；清单是数据库里的行，
> 恢复逐个写回。tar 包做不到"只搬变化的文件"，也没法在不读整个包的情况下回答
> "某一路径上次备份的摘要是什么"。

---

## 1. 语义

```text
工作区目录 ──扫描──► 清单行（workspace_files）
     │                 │
     │ 变化过的字节     └─ sha256 ──► <data_dir>/blobs/<前两位>/<sha256>
     ▼
  unsaved（太大 / 读不了 / 写 blob 失败）
```

| 概念 | 含义 |
|---|---|
| `synced` | 这次写入/更新了内容的清单行（blob 已就绪） |
| `skipped` | `size + mtime_ns` 命中清单、直接复用摘要的行（**不读文件**） |
| `deleted` | 清单里有、目录里确实没有、且扫描完整 → prune 掉的行 |
| `errors` | 下一次 sync 还可能救回来的未备份文件（`unreadable` / `failed`） |
| `oversized` | 永久失败（`too_large` / `path_too_long`） |
| `unsaved` | 未备份文件明细（最多列 50 条，`unsaved_count` 给总数） |
| `total_size` | 这次 pass 之后清单的字节和 |
| `max_file_bytes` | 本次单文件上限；`null` = 不限制 |

### 增量

扫描先比 `size_bytes + mtime_ns`：命中就复用清单里的 `sha256`，**不打开文件**。
不命中才读字节、算 sha256。内容没变但 mtime 变了（`touch`、恢复、拷贝）时，
只刷清单 stamp，不重写 blob——这算 `skipped` 而不是 `synced`。

### 去重

blob 的键就是 sha256，`put` 幂等：同一份字节只写一次。清单仍然每个路径一行，
所以"两个工作区里内容相同的文件"共用一份 blob，但各自的清单独立。

### `backed_up` 列

`backed_up = false` 表示**事实记下了、字节没落 blob**：写 blob 失败的行会以
`size/mtime/sha256` + `backed_up=false` 落下，好处是

1. 下一次 sync 不会因为 `size+mtime` 命中而跳过重试（快路径要求 `backed_up`）；
2. `backup-status` 把它报成 `modified`，前端能看到"这个文件还没备份"；
3. 即使目录随后被删，这一行仍是它唯一的历史（prune 前 `backed_up=false` 的行
   也会被扫描结果保护）。

### 保守 prune

只有同时满足下面三条才删清单里多出来的行：

1. 扫描**没有读错误**（目录读不了时"文件不见了"可能只是没读到）；
2. `workspace_backup_state.restore_incomplete = false`（上次快照恢复没缺文件）；
3. 没有挂着的恢复选择（目录整块不见时会先置标记，而不是当成用户删光了）。

代价是可能留下过期的清单行；收益是"唯一一份记录"不会被一次失败扫描抹掉。

---

## 2. 接口

三条路由挂在 `files` 子路由（`crates/roostbot-api/src/routes/files.rs` 的 `ROUTES`）：

### `POST /api/v1/workspaces/{workspace_id}/files/backup`

```json
{
  "workspace_id": "…",
  "synced": 2,
  "skipped": 0,
  "deleted": 0,
  "errors": 0,
  "oversized": 0,
  "total_size": 13,
  "max_file_bytes": 33554432,
  "unsaved": [{"path": "big.bin", "reason": "too_large", "size": 104857600}],
  "unsaved_count": 1
}
```

- 目录整块不见了（清单非空）→ 置恢复选择标记并返回全 0（不是 409）：
  前端从 `backup-status.restore_offered_at` 看到待选择；
- 同工作区已有一次扫描 → **409** `{"detail": {"code": "backup_in_progress"}}`。

### `GET /api/v1/workspaces/{workspace_id}/files/backup-status`

```json
{
  "workspace_id": "…",
  "backed_up": ["unchanged.txt"],
  "modified": ["changed.txt"],
  "untracked": ["new.txt"],
  "total_backed_up_size": 10,
  "restore_offered_at": null,
  "restore_incomplete": false,
  "last_backed_up_at": "2026-11-28T12:00:00.000Z"
}
```

分类只看 `size + mtime`（状态接口在每次文件列表刷新时被调用，哈希整棵树会把
"看一眼"变成一次备份）：

| 条件 | 分类 |
|---|---|
| 清单有行、`size` 与 `mtime_ns` 都相同、`backed_up` | `backed_up` |
| 清单有行、其余情况 | `modified` |
| 清单没有行 | `untracked` |

目录整块不见 / 恢复选择挂着 / 扫描读不了时，退回"清单即事实"：
清单里每行都是 `backed_up`，另外两类为空（与 dsalpha 沙箱停止时的行为一致）。

### `POST /api/v1/workspaces/{workspace_id}/files/restore-choice`

请求体：`{"choice": "snapshot" | "empty_folder"}`（非法 body → 400 `invalid_body`）。

```json
{
  "workspace_id": "…",
  "choice": "snapshot",
  "restored": 2,
  "failed": [{"path": "a.txt", "reason": "blob_missing"}],
  "restore_incomplete": false,
  "restore_offered_at": null
}
```

- `snapshot`：把清单里 `backed_up` 的行按 blob 写回工作区（父目录逐级安全创建，
  文件 tmp + rename）；成功的行刷新 size/mtime，紧跟的状态接口不会报 `modified`。
  有失败 → `restore_incomplete = true`，下一次 sync 因此不 prune。
- `empty_folder`：只消费标记 + 把工作区目录当成空的建出来，清单保持原样；
  下一次 backup 跟着空目录 prune（"备份跟着文件夹走"）。
- 没有待选择的恢复（目录已经回来了，或另一个标签页先选了）→ **409**
  `{"detail": {"code": "no_restore_offer"}}`；
- 标记在恢复**之前**被原子消费；恢复本身报错（存储不可用 / 目录建不出来）时
  会把它放回去并置 `restore_incomplete = true`，同一个选择可以重试。

> 与 dsalpha 的差异：dsalpha 的 `restore-choice` 回整个 workspace 对象；本部署的
> 恢复标记在 `workspace_backup_state`（不在 `workspaces` 行上），回 workspace
> 看不到刚消费的标记，所以回选择结果本身。前端调用点
> `web/src/pages/ChatAgent/utils/api/workspaces.ts:182` 只关心结果。

---

## 3. 锁

**每工作区同一时刻只允许一次扫描**。租约在 `workspace_backup_state` 行上：

```sql
insert into workspace_backup_state (workspace_id, scan_token, scan_expires_at)
values ($1, $2, now() + ($3 * interval '1 second'))
on conflict (workspace_id) do update
set scan_token = excluded.scan_token, scan_expires_at = excluded.scan_expires_at
where scan_token is null or scan_expires_at is null or scan_expires_at < now()
returning scan_token
```

- `returning` 有行 = 抢到；没有 = 409 `backup_in_progress`；
- 到期时间由**拿租约的人**按 `SCAN_LEASE_SECS`（600 秒）决定，后来者用更长的
  TTL 也不能续租别人的锁；
- 进程崩了，租约到期自动放行（不会永久卡"备份进行中"）；
- 释放只释放自己 token 的那个；释放失败只记 warn，TTL 兜底；
- `backup-status` 只读，不拿锁（它不写清单）。

内存实现同语义：`HashMap<WorkspaceId, (token, Instant 到期时间)>`。

---

## 4. 路径安全

清单路径一律**相对工作区根**、分隔符 `/`：

- 扫描不跟随符号链接（`DirEntry::file_type`），链接 / socket / fifo 一律跳过；
- 清单路径上限 1024 字节（`path_too_long`），超过不记录；
- 恢复时 `normalize_relative` 拒绝：空串、NUL、绝对路径、Windows 盘符、反斜杠、
  `.` / `..` 成分；
- 恢复逐级建目录（`ensure_safe_dir`）：已存在的成分若是符号链接或不是目录 →
  拒绝。`create_dir_all` 会安静地跟着链接走，一个指向 `/etc` 的链接就能把恢复
  写到工作区外；
- 目标文件若是符号链接 / 目录 → 拒绝；写入走同目录 tmp + rename。

已知窗口：检查与 rename 之间是 TOCTOU（有人在恢复过程中替换父目录的链接）。
工作区目录只有本进程与用户自己的工具会写；需要更强保证时把父目录打开成 fd 再
`openat`/`renameat`（未做，见 §6）。

---

## 5. 存储布局与 S3 trait 缝

```text
<data_dir>/blobs/<sha256 前两位>/<sha256>
```

- 两级目录只为避免单目录几万个文件；前两位是摘要的一部分，路径可复现；
- 写入是**同目录 tmp + rename**：同目录保证不跨文件系统（跨设备 rename 会退化成
  复制，不再原子）；写一半退出只留 `.tmp`，`get` 永远读最终路径；
- 同摘要已存在且长度相同 → 直接成功，不重写（去重）；长度不同 → 覆盖修复。

`roostbot_store::BlobStore` 是唯一接口：

```rust
async fn put(&self, digest: &str, bytes: &[u8]) -> Result<(), BlobError>;
async fn get(&self, digest: &str) -> Result<Option<Vec<u8>>, BlobError>;
async fn has(&self, digest: &str) -> Result<bool, BlobError>;
async fn delete(&self, digest: &str) -> Result<(), BlobError>;
```

接 S3 / 对象存储时**只加一个实现**（例如 `S3BlobStore`），路由、清单、恢复逻辑
都不动。接口约束：`put` 幂等、原子、`get` 只对"不存在"返回 `Ok(None)`。
`AppState::workspace_blobs: Arc<dyn BlobStore>` 是注入点；测试可以换成内存实现。

blob 的**所有权不在 blob 层**：同一份字节可能被多个工作区引用，删除要等清单
引用计数（配额 / GC 时再做，见 §6）。

---

## 6. 未做（明确留给后续）

- **S3 / 对象存储**：只有 trait 缝与本地实现；没有 `S3BlobStore`、没有预签名直传。
- **配额 / GC**：没有"工作区备份总大小上限"，也没有"清单不再引用的 blob 清理"。
  现在 blob 只增不减。
- **目录 / 符号链接的清单行**：只备份普通文件；空目录、权限位、符号链接本身
  不记录、不恢复（dsalpha 的 manifest 记了 kind/mode，这里没做）。
- **跨电脑 / 沙箱**：备份的是控制面看到的 `<data_dir>/workspaces/...`（HTTP 文件
  面同一份），不是远端沙箱里的树。
- **TOCTOU 的 fd 级加固**（见 §4）。
- **可配置的排除规则**：`.agents` / `.roboroot` / `.git` / 依赖目录 / 缓存目录
  编在 `EXCLUDED_DIRS` 等常量里，没有 per-workspace 配置。

---

## 7. 测试

| 层 | 文件 | 覆盖 |
|---|---|---|
| blob | `crates/roostbot-store/src/blobs/local.rs` | 布局、去重不重写、缺失不报错、非法摘要、删除 |
| 清单 / 租约 | `crates/roostbot-store/src/workspace_files/memory.rs` | upsert / prune / 租约互斥与过期 / 恢复标记一次消费 |
| 扫描 / 同步 / 恢复 | `crates/roostbot-api/src/workspace_backup.rs` | 内部目录与链接跳过、超限、三分类、增量、去重、prune、缺 blob、路径逃逸、并发扫描 |
| HTTP 契约 | `apps/server/tests/api_workspace_backup.rs` | 三条路由的状态码与响应形状、归属 404、空目录 / 快照两条恢复路径、`no_restore_offer` |

测试全部离网：内存 store + 临时 `data_dir`，文件真的落盘、blob 真的写进
`<tmp>/blobs/`；`DATABASE_URL` 不参与。

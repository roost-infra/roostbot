# 批次 01：工作区与文件

> 状态：**已完成** ｜ 契约内路由 31 条：✅ 11 ／ ☐ 14 ／ ⇄ 1 ／ ⊘ 5 ｜
> 依赖：无（本批是其它工作区级批次的前置）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

让用户拥有"一个能放文件的地方"，并让 HTTP 面能列目录、读、写、删、上传。
文件不建表：磁盘是真相，DB 只记 `root_path`。

## 2. 数据模型

- `workspaces(id, user_id, name, description, access, root_path, status, created_at, updated_at)`
- `workspaces_one_home_per_user`（部分唯一索引：每人一间 home）

## 3. 接口清单（31 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/workspaces` | web/src/pages/ChatAgent/utils/api/workspaces.ts:29 |
| ✅ | `POST` | `/api/v1/workspaces` | web/src/pages/ChatAgent/utils/api/workspaces.ts:43 |
| ✅ | `DELETE` | `/api/v1/workspaces/{workspace_id}` | web/src/pages/ChatAgent/utils/api/workspaces.ts:55 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}` | web/src/pages/ChatAgent/utils/api/workspaces.ts:61 |
| ✅ | `PUT` | `/api/v1/workspaces/{workspace_id}` | web/src/pages/ChatAgent/utils/api/workspaces.ts:76 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/chart-annotations` | web/src/pages/MarketView/hooks/useChartAnnotationSync.ts:48 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/duplicate` | web/src/pages/ChatAgent/utils/api/workspaces.ts:103 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/events` | web/src/pages/ChatAgent/utils/api/workspaces.ts:245 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/file-grant` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:44 |
| ✅ | `DELETE` | `/api/v1/workspaces/{workspace_id}/files` | web/src/pages/ChatAgent/utils/api/files.ts:297 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/files` | web/src/pages/ChatAgent/utils/api/messages.ts:841 |
| ⊘ | `POST` | `/api/v1/workspaces/{workspace_id}/files/backup` | web/src/pages/ChatAgent/utils/api/files.ts:258 |
| ⊘ | `GET` | `/api/v1/workspaces/{workspace_id}/files/backup-status` | web/src/pages/ChatAgent/utils/api/files.ts:264 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/files/download` | web/src/pages/ChatAgent/utils/api/files.ts:51 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/files/download-url` | web/src/pages/ChatAgent/utils/api/files.ts:228 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/files/read` | web/src/pages/ChatAgent/utils/api/files.ts:34 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/files/resolve` | web/src/pages/ChatAgent/utils/api/files.ts:21 |
| ⊘ | `POST` | `/api/v1/workspaces/{workspace_id}/files/restore-choice` | web/src/pages/ChatAgent/utils/api/workspaces.ts:182 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/files/upload` | web/src/pages/ChatAgent/utils/api/files.ts:317 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads` | web/src/pages/ChatAgent/utils/api/files.ts:372 |
| ☐ | `DELETE` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}` | web/src/pages/ChatAgent/utils/api/files.ts:403 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}` | web/src/pages/ChatAgent/utils/api/files.ts:396 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete` | web/src/pages/ChatAgent/utils/api/files.ts:388 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts` | web/src/pages/ChatAgent/utils/api/files.ts:380 |
| ✅ | `PUT` | `/api/v1/workspaces/{workspace_id}/files/write` | web/src/pages/ChatAgent/utils/api/files.ts:276 |
| ⊘ | `GET` | `/api/v1/workspaces/{workspace_id}/move` | web/src/pages/ChatAgent/utils/api/workspaces.ts:138 |
| ⊘ | `POST` | `/api/v1/workspaces/{workspace_id}/move` | web/src/pages/ChatAgent/utils/api/workspaces.ts:128 |
| ⇄ | `POST` | `/api/v1/workspaces/{workspace_id}/move/cancel` | web/src/pages/ChatAgent/utils/api/workspaces.ts:151 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/refresh` | web/src/pages/ChatAgent/utils/api/sandbox.ts:19 |
| ✅ | `POST` | `/api/v1/workspaces/home` | web/src/pages/ChatAgent/utils/api/workspaces.ts:70 |
| ☐ | `POST` | `/api/v1/workspaces/reorder` | web/src/pages/ChatAgent/utils/api/workspaces.ts:82 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- `root_path` **必须服务端决定**（`<data_dir>/workspaces/<id>`）；请求体里出现该字段要忽略。
- 所有文件操作走 `roostbot-tools::FileSystem`（异步 trait），复用它的路径校验：拒绝绝对路径、`..`、NUL，canonicalize 后校验前缀（防符号链接逃逸）。
- `access` 三值映射到 `SandboxPolicy` 只在 `workspace_fs()` 一处做：`read_only` / `workspace_write` / `full`。
- 上传 v1 只做单次 JSON（`content_base64`，≤1 MiB），**不做分片**；分片是独立工程。
- 错误一律对象 detail：`path_invalid` / `write_denied` / `directory_not_empty`。

## 5. 验收标准（可执行）

- `POST /workspaces` → 201，`root_path` 由服务端生成
- `GET/POST /workspaces/home` 两次返回同一 id（唯一索引生效）
- `write → read` 往返一致；`../../etc/passwd` 被拒且错误里不含宿主绝对路径
- `read_only` 工作区写入 → 403 `write_denied`；删非空目录 → 409

## 6. 风险与已知取舍

- 不要实现 `/workspaces/quota`——配额已移交 `roost-console`。
- 本批**没有** `POST /threads`；线程由发消息时创建并挂到 home 工作区。

## 7. 明确不做

- 分片上传 5 条
- move/duplicate/reorder/refresh
- sandbox/* 11 条（等容器）
- skills/share-links/artifacts 子路由

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

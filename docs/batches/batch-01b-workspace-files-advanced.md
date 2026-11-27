# 批次 01b：工作区与文件（进阶）

> 状态：**未开始** ｜ 契约内路由 19 条：✅ 19 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1（工作区与文件）+ 批次 4（制品）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把工作区与文件补齐到前端能真正用：分片上传、下载与大文件下载链接、路径解析、工作区复制/重排/刷新/事件流、文件授权、图表批注、工作区级制品列表。

## 2. 数据模型

- `file_uploads(id, workspace_id, path, size_bytes, part_size, parts jsonb, status, created_at)`
- `file_grants(token, workspace_id, path, expires_at, created_at)`
- `chart_annotations(id, workspace_id, chart_id, payload jsonb, created_at)`
- `workspace_events(id, workspace_id, kind, payload jsonb, created_at)`

## 3. 接口清单（19 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/artifacts` | web/src/pages/ChatAgent/utils/api/artifacts.ts:40 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/artifacts` | web/src/pages/ChatAgent/utils/api/artifacts.ts:46 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/chart-annotations` | web/src/pages/MarketView/hooks/useChartAnnotationSync.ts:48 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/duplicate` | web/src/pages/ChatAgent/utils/api/workspaces.ts:103 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/events` | web/src/pages/ChatAgent/utils/api/workspaces.ts:245 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/file-grant` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:44 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/files/download` | web/src/pages/ChatAgent/utils/api/files.ts:51 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/files/download-url` | web/src/pages/ChatAgent/utils/api/files.ts:228 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/files/resolve` | web/src/pages/ChatAgent/utils/api/files.ts:21 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads` | web/src/pages/ChatAgent/utils/api/files.ts:372 |
| ✅ | `DELETE` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}` | web/src/pages/ChatAgent/utils/api/files.ts:403 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}` | web/src/pages/ChatAgent/utils/api/files.ts:396 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete` | web/src/pages/ChatAgent/utils/api/files.ts:388 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts` | web/src/pages/ChatAgent/utils/api/files.ts:380 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/move` | web/src/pages/ChatAgent/utils/api/workspaces.ts:138 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/move` | web/src/pages/ChatAgent/utils/api/workspaces.ts:128 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/move/cancel` | web/src/pages/ChatAgent/utils/api/workspaces.ts:151 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/refresh` | web/src/pages/ChatAgent/utils/api/sandbox.ts:19 |
| ✅ | `POST` | `/api/v1/workspaces/reorder` | web/src/pages/ChatAgent/utils/api/workspaces.ts:82 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 分片上传：`init` 返回 `upload_id` 与 `part_size`；`parts` 必须**按 part 号幂等**（重传同号覆盖）；`complete` 前校验**全部 part 到齐且 sha256 一致**，缺片 409 `upload_incomplete`。
- `download` 走流式（不要整文件读进内存）；`download-url` 返回**带签名的临时 URL**（有效期 ≤5 分钟），签名密钥来自 `SecretBox`，URL 里不出现宿主绝对路径。
- `resolve` 把"用户输入的路径"解析成规范形态（相对 workspace root），越界 → 400 `path_invalid`，响应只给相对路径。
- `duplicate` 复制整棵目录树，**排除 `.agents/`**（记忆不随工作区复制）；单次上限 5 000 文件 / 200 MiB。
- `refresh` 只重算体积与文件数（不重建目录），返回 `{files, bytes}`。
- `file-grant` 是**只读、限定单文件、带过期**的令牌；不能授予目录、不能写。
- `events` 返回工作区变更流（上传/写入/删除/复制），分页用 `?after=`；不做 SSE（用轮询）。
- `chart-annotations` 按 `chart_id` 分组，PATCH 语义是整条替换。

## 5. 验收标准（可执行）

- 分片上传 3 片 → complete → 文件内容与 sha256 一致；缺一片 → 409 upload_incomplete
- download 大文件（>8 MiB）不 OOM（流式），Content-Length 正确
- download-url 过期后 → 403 `url_expired`；URL 里不含宿主路径
- resolve 传 `../../etc/passwd` → 400 且错误里不含宿主路径
- duplicate 后新工作区不含 `.agents/`
- file-grant 只能读一个文件、过期后 403
- events 分页 `after` 正确、`reorder` 改变列表顺序

## 6. 风险与已知取舍

- 分片上传的并发 complete 与重传要防重复合并；用 upload 行做 CAS。
- `download-url` 的签名 URL 一旦泄露等同于只读授权，有效期必须短。
- chart-annotations 与渠道前端强耦合，字段以契约里的调用点为准。

## 7. 明确不做

- 分片上传的断点续传（v1 允许客户端重传整片）
- files/backup 三条（暂缓：需要对象存储与恢复流程）
- workspaces/move 两条（暂缓：跨机器移动依赖批次 11 的 computers）
- workspaces/quota（移交 roost-console）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

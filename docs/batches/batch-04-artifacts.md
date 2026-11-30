# 批次 04：制品

> 状态：**已完成** ｜ 契约内路由 21 条：✅ 21 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：依赖批次 1（工作区目录）；binding 依赖批次 3（线程）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

工作区里的文件 → 可分享的制品：版本快照、分享码、绑定线程、评论。

## 2. 数据模型

- `artifacts(id, workspace_id, path, name, code, shared_at, keep_updated, latest_seq, bound_thread_id, origin_thread_id)`
- `artifact_versions(artifact_id, seq, entry_path, byte_len, sha256, origin)`
- `artifact_comments` / `artifact_reads`
- 批次 4b：`artifact_comment_messages` / `artifact_comment_reads` / `artifact_left_out` / `artifact_grants`

## 3. 接口清单（21 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/artifacts/{artifact_id}` | web/src/pages/ChatAgent/utils/api/artifacts.ts:52 |
| ✅ | `PATCH` | `/api/v1/artifacts/{artifact_id}` | web/src/pages/ChatAgent/utils/api/artifacts.ts:57 |
| ✅ | `DELETE` | `/api/v1/artifacts/{artifact_id}/binding` | web/src/pages/ChatAgent/utils/api/artifacts.ts:76 |
| ✅ | `PUT` | `/api/v1/artifacts/{artifact_id}/binding` | web/src/pages/ChatAgent/utils/api/artifacts.ts:71 |
| ✅ | `GET` | `/api/v1/artifacts/{artifact_id}/comments` | web/src/pages/ChatAgent/utils/api/artifacts.ts:145 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/comments` | web/src/pages/ChatAgent/utils/api/artifacts.ts:154 |
| ✅ | `DELETE` | `/api/v1/artifacts/{artifact_id}/comments/{comment_id}` | web/src/pages/ChatAgent/utils/api/artifacts.ts:183 |
| ✅ | `PATCH` | `/api/v1/artifacts/{artifact_id}/comments/{comment_id}` | web/src/pages/ChatAgent/utils/api/artifacts.ts:178 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/comments/{comment_id}/messages` | web/src/pages/ChatAgent/utils/api/artifacts.ts:164 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/comments/{comment_id}/read` | web/src/pages/ChatAgent/utils/api/artifacts.ts:195 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/comments/read` | web/src/pages/ChatAgent/utils/api/artifacts.ts:201 |
| ✅ | `GET` | `/api/v1/artifacts/{artifact_id}/destinations` | web/src/pages/ChatAgent/utils/api/artifacts.ts:88 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/grant` | web/src/pages/ChatAgent/utils/api/artifacts.ts:133 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/left-out` | web/src/pages/ChatAgent/utils/api/artifacts.ts:63 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/publish` | web/src/pages/ChatAgent/utils/api/artifacts.ts:115 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/status` | web/src/pages/ChatAgent/utils/api/artifacts.ts:103 |
| ✅ | `POST` | `/api/v1/artifacts/{artifact_id}/unshare` | web/src/pages/ChatAgent/utils/api/artifacts.ts:121 |
| ✅ | `GET` | `/api/v1/artifacts/{artifact_id}/versions` | web/src/pages/ChatAgent/utils/api/artifacts.ts:127 |
| ✅ | `GET` | `/api/v1/artifacts/threads/{thread_id}/queued-comments` | web/src/pages/ChatAgent/utils/api/artifacts.ts:208 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/artifacts` | web/src/pages/ChatAgent/utils/api/artifacts.ts:40 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/artifacts` | web/src/pages/ChatAgent/utils/api/artifacts.ts:46 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 发布 = **快照复制**到 `<data>/artifacts/<id>/<seq>/`，不是引用；之后工作区改文件不影响已发布版本。
- `sha256` 相同 → 不新增版本（幂等）；`unshare` 后再次发布**生成新分享码**。
- 目录制品上限：200 文件 / 50 MiB，超限 400 `artifact_too_large`；`.agents/`、单文件 > 10 MiB、二进制不进快照，记进 left-out。
- 分享码 8 位 base32，字符集去掉易混字符；不可枚举。
- destinations 按 binding → `other_preference.artifact_comment_destination`（beside/creator/new）→ new 解析；没有可用目标时 `configured:false`，**不编造**目标。
- `grant` 只允许只读、必须带过期；同一目标重复授权幂等。

## 5. 验收标准（可执行）

- publish 产生 version + code；重复 publish 同内容不新增版本
- unshare 后旧码失效、再 publish 换新码
- 非作者改/删评论 → 403；不存在的制品 → 404 对象 detail
- 评论回复 seq 递增；单条已读幂等且只减少该条的未读
- status：有版本 = ready，无版本 = failed `version_missing`；queued-comments 按 `?after=` 分页、跨用户 404
- destinations：有/无 binding、有/无 creator、偏好三种取值都解析正确；binding 不可用线程 409 `destination_unavailable`
- 评论省略 delivery/thread 时按默认目标排队；显式 thread_id 单条覆盖；send 点名评论进本轮上下文并置 sent

## 6. 风险与已知取舍

- `artifacts.workspace_id` 的外键在 0009 才补，之前只有裸 uuid。

## 7. 明确不做

- 公开访问限流

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

# dsalpha 接口实现顺序（按可交付切片分批）

> 依据 `contract/api-contract.json`（342 条）。**不按模块铺开，按"能演示的一条链路"分批**：
> 每批结束时应当有一个可运行的端到端场景，而不是 N 个孤立的 CRUD。

## 总览

| 批次 | 范围 | 条数 | 出口（可演示） |
|---|---|---:|---|
| **1** | workspaces CRUD + files | ~14 | 建工作区、上传/读/写/删文件 |
| **2** | users + auth + models | ~10 | 我是谁、我的套餐、可用模型、选模型 |
| **3** | threads 补齐 + approvals | ~10 | 完整聊天闭环（含审批卡） |
| **4** | artifacts（产物） | 19 | agent 产出文件 → 侧栏可预览、分享 |
| **5** | mcp（工具接入） | 28 | 挂一个 MCP server，agent 能用它的工具 |
| **6** | bots / rooms / dm | 26 | 多智能体房间 |
| **7** | automations | 13 | 定时任务 |
| **8** | market-data / memo / memory / knowledge | 28 | 行情与记忆 |
| **9** | claude-code / wechat / composio / plugins | 33 | 支线 |

**P0 125 条落在 1–5 批**；6–9 是 P1/P2。

---

## 批次 1：workspaces + files（当前）

### 第一批实现（12 条）

```
GET    /api/v1/workspaces
POST   /api/v1/workspaces
GET    /api/v1/workspaces/{id}
PUT    /api/v1/workspaces/{id}
DELETE /api/v1/workspaces/{id}
GET    /api/v1/workspaces/home
GET    /api/v1/workspaces/quota            （先返回固定配额）

GET    /api/v1/workspaces/{id}/files       （列目录）
GET    /api/v1/workspaces/{id}/files/read
PUT    /api/v1/workspaces/{id}/files/write
DELETE /api/v1/workspaces/{id}/files
POST   /api/v1/workspaces/{id}/files/upload （单次上传，v1 不做分片）
```

### 明确不做（第二批）

分片上传（`files/uploads/*` 5 条）、`files/download-url`、`files/backup*`、
`files/resolve`、`file-grant`、`move`（3 条）、`duplicate`、`refresh`、
`sandbox/*`（11 条，等容器）、`mcp/servers`（归第 5 批）、`skills`、`share-links`、
`chart-annotations`、`reorder`。

理由：分片上传与断点续传是独立工程；沙箱类要等 ADR 0011 的容器落地。

### 数据模型决定

- `workspaces(id, user_id, name, description, access, root_path, created_at, updated_at)`；
- **文件不建表**：文件就在 `root_path` 下的真实目录里，列目录/读写都用 `roostbot-tools` 的 `LocalFs`（同一套路径校验）；
- `quota` 先返回固定值（`storage_bytes: 5GiB`），接计费前不做真实统计。

---

## 批次之间必须遵守的一条

**每批结束时更新 `contract/implemented-routes.json`**（`scripts/sync-contract.mjs` 生成），
让"已实现 / 已声明"的差异始终可见；不要出现"代码里有、清单里没有"的路由。

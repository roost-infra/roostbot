# 批次 05：MCP（工作区级配置）

> 状态：**已完成（配置面）** ｜ 契约内路由 34 条：✅ 12 ／ ☐ 22 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：依赖批次 1（workspaces 外键）；执行依赖容器（ADR 0011）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

MCP server 是**工作区级**配置，进程跑在用户沙箱里；控制面只存配置、转发、缓存工具清单。

## 2. 数据模型

- `mcp_servers(workspace_id, name, transport, command/args/env_refs, url/header_refs, enabled, tools, tools_synced_at)`
- `mcp_vault_secrets(workspace_id, name, ciphertext, fingerprint)`

## 3. 接口清单（34 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/mcp/brokerages` | web/src/pages/ChatAgent/utils/api/brokerages.ts:68 |
| ☐ | `PATCH` | `/api/v1/mcp/brokerages/{name}/enabled` | web/src/pages/ChatAgent/utils/api/brokerages.ts:78 |
| ☐ | `GET` | `/api/v1/mcp/brokerages/{name}/icon` | web/src/lib/brandArt.ts:130 |
| ☐ | `GET` | `/api/v1/mcp/builtin-servers` | web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:24 |
| ☐ | `PATCH` | `/api/v1/mcp/builtin-servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:32 |
| ☐ | `GET` | `/api/v1/mcp/builtin-servers/{name}/tools` | web/src/pages/ChatAgent/utils/api/mcp.ts:688 |
| ☐ | `GET` | `/api/v1/mcp/oauth/callback` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:17 |
| ☐ | `POST` | `/api/v1/mcp/oauth/start-pending` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:392 |
| ☐ | `POST` | `/api/v1/mcp/oauth/start-pending/upload` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:387 |
| ✅ | `GET` | `/api/v1/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:641 |
| ☐ | `POST` | `/api/v1/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:699 |
| ☐ | `DELETE` | `/api/v1/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:712 |
| ☐ | `PUT` | `/api/v1/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:707 |
| ☐ | `PATCH` | `/api/v1/mcp/servers/{name}/binding` | web/src/pages/ChatAgent/utils/api/mcp.ts:737 |
| ☐ | `PATCH` | `/api/v1/mcp/servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcp.ts:719 |
| ☐ | `PATCH` | `/api/v1/mcp/servers/{name}/new-workspaces` | web/src/pages/ChatAgent/utils/api/mcp.ts:726 |
| ☐ | `DELETE` | `/api/v1/mcp/servers/{name}/oauth` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:401 |
| ☐ | `POST` | `/api/v1/mcp/servers/{name}/oauth/refresh-schemas` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:418 |
| ☐ | `POST` | `/api/v1/mcp/servers/{name}/oauth/start` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:250 |
| ☐ | `GET` | `/api/v1/mcp/servers/{name}/tools` | web/src/pages/ChatAgent/utils/api/mcp.ts:664 |
| ☐ | `POST` | `/api/v1/mcp/servers/import` | web/src/pages/ChatAgent/utils/api/mcp.ts:749 |
| ✅ | `POST` | `/api/v1/mcp/servers/probe` | web/src/pages/ChatAgent/utils/api/mcp.ts:606 |
| ☐ | `GET` | `/api/v1/mcp/vault/blueprints` | web/src/pages/ChatAgent/utils/api/userVault.ts:46 |
| ✅ | `GET` | `/api/v1/mcp/vault/secrets` | web/src/pages/ChatAgent/utils/api/userVault.ts:22 |
| ✅ | `POST` | `/api/v1/mcp/vault/secrets` | web/src/pages/ChatAgent/utils/api/userVault.ts:56 |
| ✅ | `DELETE` | `/api/v1/mcp/vault/secrets/{name}` | web/src/pages/ChatAgent/utils/api/userVault.ts:76 |
| ✅ | `PUT` | `/api/v1/mcp/vault/secrets/{name}` | web/src/pages/ChatAgent/utils/api/userVault.ts:64 |
| ☐ | `GET` | `/api/v1/mcp/vault/secrets/{name}/reveal` | web/src/pages/ChatAgent/utils/api/userVault.ts:70 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:392 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:415 |
| ✅ | `PUT` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:429 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover` | web/src/pages/ChatAgent/utils/api/mcp.ts:452 |
| ✅ | `PATCH` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcp.ts:441 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers/import` | web/src/pages/ChatAgent/utils/api/mcp.ts:629 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 密钥**只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 vault（密文 + 指纹），永不回显。
- `discover` / `probe` 在沙箱未就绪时返回 **503 `sandbox_not_ready`**，**不许伪造工具清单**。
- 工具清单缓存 10 分钟或配置变更即失效；单工作区 server 上限 20。
- `import` 整体原子：任一条非法则全部不落库，返回第一个错误位置。
- server 配置变更要撤销该 server 的 `approval_rules`（换进程 = 换能力）。

## 5. 验收标准（可执行）

- stdio 缺 command / sse 缺 url → 400；非法 name → 400
- vault 明文不出现在响应、列表、Debug
- discover 返回 503 且带 workspace_id
- import 第 3 条非法 → 一条都没落库

## 6. 风险与已知取舍

- 执行面（真连、工具注入 ToolSurface、runner 的 `/mcp/call`）要等容器，属 5b。

## 7. 明确不做

- brokerages（券商，已划出）
- builtin-servers
- oauth 6 条
- binding/new-workspaces
- vault reveal

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

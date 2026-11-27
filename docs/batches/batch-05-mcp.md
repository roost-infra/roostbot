# 批次 05：MCP（工作区级 + 用户级 + 内置目录）

> 状态：**已完成（配置面）** ｜ 契约内路由 34 条：✅ 26 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 8 ｜
> 依赖：依赖批次 1（workspaces 外键）；执行依赖容器（ADR 0011）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

MCP server 进程跑在用户沙箱里；配置分**工作区级**与**用户级**（跨工作区），内置目录是部署静态清单 + 每用户开关；控制面只存配置、转发、缓存工具清单。

## 2. 数据模型

- `mcp_servers(scope, workspace_id/user_id, name, transport, command/args/env_refs, url/header_refs, enabled, new_workspaces, tools, tools_synced_at)`：`scope=user` 行 `workspace_id is null`
- `mcp_vault_secrets(workspace_id, name, ciphertext, fingerprint)`
- `mcp_builtin_enabled(user_id, name, enabled)`：内置服务清单不落库，只有每用户开关

## 3. 接口清单（34 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/mcp/brokerages` | web/src/pages/ChatAgent/utils/api/brokerages.ts:68 |
| ⊘ | `PATCH` | `/api/v1/mcp/brokerages/{name}/enabled` | web/src/pages/ChatAgent/utils/api/brokerages.ts:78 |
| ⊘ | `GET` | `/api/v1/mcp/brokerages/{name}/icon` | web/src/lib/brandArt.ts:130 |
| ✅ | `GET` | `/api/v1/mcp/builtin-servers` | web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:24 |
| ✅ | `PATCH` | `/api/v1/mcp/builtin-servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:32 |
| ✅ | `GET` | `/api/v1/mcp/builtin-servers/{name}/tools` | web/src/pages/ChatAgent/utils/api/mcp.ts:688 |
| ⊘ | `GET` | `/api/v1/mcp/oauth/callback` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:17 |
| ⊘ | `POST` | `/api/v1/mcp/oauth/start-pending` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:392 |
| ⊘ | `POST` | `/api/v1/mcp/oauth/start-pending/upload` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:387 |
| ✅ | `GET` | `/api/v1/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:641 |
| ✅ | `POST` | `/api/v1/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:699 |
| ✅ | `DELETE` | `/api/v1/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:712 |
| ✅ | `PUT` | `/api/v1/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:707 |
| ✅ | `PATCH` | `/api/v1/mcp/servers/{name}/binding` | web/src/pages/ChatAgent/utils/api/mcp.ts:737 |
| ✅ | `PATCH` | `/api/v1/mcp/servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcp.ts:719 |
| ✅ | `PATCH` | `/api/v1/mcp/servers/{name}/new-workspaces` | web/src/pages/ChatAgent/utils/api/mcp.ts:726 |
| ⊘ | `DELETE` | `/api/v1/mcp/servers/{name}/oauth` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:401 |
| ⊘ | `POST` | `/api/v1/mcp/servers/{name}/oauth/refresh-schemas` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:418 |
| ✅ | `POST` | `/api/v1/mcp/servers/{name}/oauth/start` | web/src/pages/ChatAgent/utils/api/mcpOauth.ts:250 |
| ✅ | `GET` | `/api/v1/mcp/servers/{name}/tools` | web/src/pages/ChatAgent/utils/api/mcp.ts:664 |
| ✅ | `POST` | `/api/v1/mcp/servers/import` | web/src/pages/ChatAgent/utils/api/mcp.ts:749 |
| ✅ | `POST` | `/api/v1/mcp/servers/probe` | web/src/pages/ChatAgent/utils/api/mcp.ts:606 |
| ✅ | `GET` | `/api/v1/mcp/vault/blueprints` | web/src/pages/ChatAgent/utils/api/userVault.ts:46 |
| ✅ | `GET` | `/api/v1/mcp/vault/secrets` | web/src/pages/ChatAgent/utils/api/userVault.ts:22 |
| ✅ | `POST` | `/api/v1/mcp/vault/secrets` | web/src/pages/ChatAgent/utils/api/userVault.ts:56 |
| ✅ | `DELETE` | `/api/v1/mcp/vault/secrets/{name}` | web/src/pages/ChatAgent/utils/api/userVault.ts:76 |
| ✅ | `PUT` | `/api/v1/mcp/vault/secrets/{name}` | web/src/pages/ChatAgent/utils/api/userVault.ts:64 |
| ⊘ | `GET` | `/api/v1/mcp/vault/secrets/{name}/reveal` | web/src/pages/ChatAgent/utils/api/userVault.ts:70 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:392 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers` | web/src/pages/ChatAgent/utils/api/mcp.ts:415 |
| ✅ | `PUT` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}` | web/src/pages/ChatAgent/utils/api/mcp.ts:429 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover` | web/src/pages/ChatAgent/utils/api/mcp.ts:452 |
| ✅ | `PATCH` | `/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled` | web/src/pages/ChatAgent/utils/api/mcp.ts:441 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/mcp/servers/import` | web/src/pages/ChatAgent/utils/api/mcp.ts:629 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 密钥**只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 vault（密文 + 指纹），永不回显；`reveal` 永不做。
- `discover` / `probe` / 内置 `tools` 在沙箱未就绪时返回 **503 `sandbox_not_ready`**，**不许伪造工具清单**。
- 工具清单缓存 10 分钟或配置变更即失效；单作用域 server 上限 20。
- `import` 整体原子：任一条非法则全部不落库，返回第一个错误位置。
- server 配置变更要撤销该 server 的 `approval_rules`（换进程 = 换能力）。
- 用户级可见性：工作区列表 = 自有 + `new_workspaces=true` 的用户级（后者 `source:"user"`），同名以自有为准。
- `binding` 只接受 vault 里已存在的 secret 名：不存在 → 400 `secret_not_found`；用户级没有独立 vault。
- `oauth/start` 无部署配置 → 503 `mcp_oauth_unconfigured`；回调 / token / 刷新不做。

## 5. 验收标准（可执行）

- stdio 缺 command / sse 缺 url → 400；非法 name → 400
- vault 明文不出现在响应、列表、Debug
- discover 返回 503 且带 workspace_id
- import 第 3 条非法 → 一条都没落库（工作区级与用户级都要）
- `new_workspaces=false` 不出现在工作区列表；`=true` 出现且 `source:"user"`
- binding 引用不存在的 secret → 400 `secret_not_found`
- builtin 清单不存在 → 200 空列表；tools → 503；oauth/start 未配置 → 503
- brokerages 3 条与 reveal 不存在（统一 404）

## 6. 风险与已知取舍

- 执行面（真连、工具注入 ToolSurface、runner 的 `/mcp/call`、内置 tools）要等容器，属 5c。
- 本仓库 vault 仍是工作区级：用户级 server 的引用只校验"任一工作区存在"，跨工作区解析可能失败。

## 7. 明确不做

- brokerages 3 条（券商连接不在本项目范围；路由不存在 → 404）
- vault/secrets/{name}/reveal（密钥永不回显）
- oauth 5 条：start-pending / upload / callback / disconnect / refresh-schemas（需要三方 OAuth 应用与回调域名）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

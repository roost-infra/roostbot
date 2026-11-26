# 批次 10：容器与执行面

> 状态：**未开始** ｜ 契约内路由 52 条：✅ 0 ／ ☐ 52 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1（工作区）+ 批次 3（审批）+ roostbot-sandbox（provider 层）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把 agent 从"只能读写文件"变成"能跑命令、能跑代码"。沙箱 provider 层（docker / daytona / e2b / ssh / local）+ 容器里的 runner，再加 PTC。

## 2. 数据模型

- `sandboxes(workspace_id, provider_kind, handle_id, state, created_at, last_seen_at)`（可选，v1 也可只放列）

## 3. 接口清单（52 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/claude-code/computers` | web/src/api/model.ts:99 |
| ☐ | `POST` | `/api/v1/claude-code/computers/{computer_id}/sign-in` | web/src/api/model.ts:117 |
| ☐ | `POST` | `/api/v1/claude-code/computers/{computer_id}/sign-in/code` | web/src/api/model.ts:122 |
| ☐ | `DELETE` | `/api/v1/claude-code/computers/{computer_id}/token` | web/src/api/model.ts:127 |
| ☐ | `PUT` | `/api/v1/claude-code/computers/{computer_id}/token` | web/src/api/model.ts:112 |
| ☐ | `GET` | `/api/v1/claude-code/custody` | web/src/api/model.ts:204 |
| ☐ | `PUT` | `/api/v1/claude-code/custody` | web/src/api/model.ts:217 |
| ☐ | `GET` | `/api/v1/claude-code/setup` | web/src/api/model.ts:161 |
| ☐ | `POST` | `/api/v1/claude-code/sign-in` | web/src/api/model.ts:232 |
| ☐ | `POST` | `/api/v1/claude-code/sign-in/code` | web/src/api/model.ts:239 |
| ☐ | `GET` | `/api/v1/claude-code/status` | web/src/api/model.ts:170 |
| ☐ | `DELETE` | `/api/v1/claude-code/token` | web/src/api/model.ts:244 |
| ☐ | `PUT` | `/api/v1/claude-code/token` | web/src/api/model.ts:225 |
| ☐ | `GET` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:42 |
| ☐ | `POST` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:65 |
| ☐ | `DELETE` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:223 |
| ☐ | `PATCH` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:150 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/always-on` | web/src/pages/ChatAgent/utils/api/computers.ts:251 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/browser-quality` | web/src/pages/ChatAgent/utils/api/computers.ts:269 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/screenshot` | web/src/pages/Computers/desktopApi.ts:42 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/session` | web/src/pages/Computers/desktopApi.ts:31 |
| ☐ | `DELETE` | `/api/v1/computers/{computer_id}/desktop/session/{session_id}` | web/src/pages/Computers/desktopApi.ts:38 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/desktop/sessions` | web/src/pages/Computers/desktopApi.ts:25 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/takeover` | web/src/pages/Computers/desktopApi.ts:31 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/events` | web/src/pages/ChatAgent/utils/api/computers.ts:322 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/files-backup` | web/src/pages/ChatAgent/utils/api/computers.ts:284 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/make-primary` | web/src/pages/ChatAgent/utils/api/computers.ts:241 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/reconnect` | web/src/pages/ChatAgent/utils/api/computers.ts:130 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/reinstall` | web/src/pages/ChatAgent/utils/api/computers.ts:112 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/spec` | web/src/pages/ChatAgent/utils/api/computers.ts:181 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/ssh` | web/src/pages/Computers/desktopApi.ts:47 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/start` | web/src/pages/ChatAgent/utils/api/computers.ts:93 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/stop` | web/src/pages/ChatAgent/utils/api/computers.ts:141 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/storage` | web/src/pages/ChatAgent/utils/api/computers.ts:298 |
| ☐ | `GET` | `/api/v1/computers/providers` | web/src/pages/ChatAgent/utils/api/computers.ts:51 |
| ☐ | `GET` | `/api/v1/computers/ssh/key` | web/src/pages/ChatAgent/utils/api/computers.ts:327 |
| ☐ | `POST` | `/api/v1/computers/ssh/pairings` | web/src/pages/ChatAgent/utils/api/computers.ts:354 |
| ☐ | `GET` | `/api/v1/computers/ssh/pairings/{token}` | web/src/pages/ChatAgent/utils/api/computers.ts:364 |
| ☐ | `POST` | `/api/v1/computers/ssh/pairings/{token}/connect` | web/src/pages/ChatAgent/utils/api/computers.ts:378 |
| ☐ | `POST` | `/api/v1/computers/ssh/probe` | web/src/pages/ChatAgent/utils/api/computers.ts:341 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-control` | web/src/pages/ChatAgent/utils/api/sandbox.ts:93 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-navigate` | web/src/pages/ChatAgent/utils/api/sandbox.ts:121 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-view` | web/src/pages/ChatAgent/utils/api/sandbox.ts:65 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/packages` | web/src/pages/ChatAgent/utils/api/sandbox.ts:14 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-health` | web/src/pages/ChatAgent/utils/api/sandbox.ts:157 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-url` | web/src/pages/ChatAgent/utils/api/sandbox.ts:24 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/sandbox/stats` | web/src/pages/ChatAgent/utils/api/sandbox.ts:9 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/start` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/stop` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |
| ☐ | `GET` | `/ws/v1/computers/{computer_id}/desktop` | web/src/pages/Computers/useDesktopSession.ts:123 |
| ☐ | `GET` | `/ws/v1/market-data/aggregates/{market}` | web/src/pages/MarketView/utils/api.ts:29 |
| ☐ | `GET` | `/ws/v1/market-data/status` | web/src/pages/MarketView/hooks/useMarketDataWS.ts:250 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- provider 只管"机器从哪来"，工具层只认 `ExecServer`（薄接口）；两者不能混。
- docker 默认 provider；`local` 默认拒绝，需 ROOSTBOT_ALLOW_LOCAL_EXEC=1 且逐命令过 ExecPolicy。
- 每个 exec 都要能走审批：ApprovalGate 的 guarded 工具含 run_command。
- 超时要 provider 侧终止（docker kill / sandbox stop），不能只 drop future。
- PTC 生成的 Python 只在沙箱里跑，永不在控制面进程执行。

## 5. 验收标准（可执行）

- 建工作区 → 起容器 → run_command 返回 exit_code/stdout/stderr
- 危险命令触发审批，拒绝后工具未执行
- 容器超时被杀，回合能继续（工具失败回模型）
- daytona provider 用假 HTTP 服务验证请求形状与错误映射

## 6. 风险与已知取舍

- Daytona 无 Rust SDK，只能按 REST 抄 Python SDK 的端点；字段变更需回归。
- ssh provider 的 bootstrap 最重，放到最后。

## 7. 明确不做

- desktop / noVNC
- browser runtime
- preview proxy
- 磁盘度量

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

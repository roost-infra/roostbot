# 批次 10：容器与执行面

> 状态：**未开始** ｜ 契约内路由 6 条：✅ 0 ／ ☐ 6 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1（工作区）+ 批次 3（审批）+ roostbot-sandbox（provider 层）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把 agent 从"只能读写文件"变成"能跑命令、能跑代码"。沙箱 provider 层（docker / daytona / e2b / ssh / local）+ 容器里的 runner，再加 PTC。

## 2. 数据模型

- `sandboxes(workspace_id, provider_kind, handle_id, state, created_at, last_seen_at)`（可选，v1 也可只放列）

## 3. 接口清单（6 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/packages` | web/src/pages/ChatAgent/utils/api/sandbox.ts:14 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-health` | web/src/pages/ChatAgent/utils/api/sandbox.ts:157 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-url` | web/src/pages/ChatAgent/utils/api/sandbox.ts:24 |
| ☐ | `GET` | `/api/v1/workspaces/{workspace_id}/sandbox/stats` | web/src/pages/ChatAgent/utils/api/sandbox.ts:9 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/start` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/stop` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |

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

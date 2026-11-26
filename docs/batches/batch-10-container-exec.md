# 批次 10：容器与执行面

> 状态：**进行中（provider 层已完成）** ｜ 契约内路由 6 条：✅ 6 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1（工作区）+ 批次 3（审批）+ feat/sandbox-providers（已合并）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把 agent 从"只能读写文件"变成"能跑命令、能跑代码"。provider 层（docker/daytona/local）已于 sandbox-providers 分支落地；本批做**接线**：run_command 工具、长命令交棒、沙箱 HTTP 接口。

## 2. 数据模型

- `command_jobs(id, thread_id, run_id, turn_id, argv, started_at, ended_at, exit_code, stdout_tail, status)`
- `sandboxes(workspace_id, provider_kind, handle_id, state, last_seen_at)`（可与 computers 合并，见批次 11）

## 3. 接口清单（6 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/packages` | web/src/pages/ChatAgent/utils/api/sandbox.ts:14 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-health` | web/src/pages/ChatAgent/utils/api/sandbox.ts:157 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/preview-url` | web/src/pages/ChatAgent/utils/api/sandbox.ts:24 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/sandbox/stats` | web/src/pages/ChatAgent/utils/api/sandbox.ts:9 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/start` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/stop` | web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- provider 只管"机器从哪来"，工具层只认 `ExecServer`（薄接口）；两者不能混。
- `run_command` 收 **shell 字符串**（容器内 `/bin/bash -lc`），argv 版留内部 API；安全靠 `ExecPolicy` + 审批，不靠"不给 shell"（dsalpha 的 bash 也是 shell 串）。
- **长命令必须交棒**：等待上限（默认 300s）到了就写 `command_jobs`，工具立刻返回，worker 的 watcher 结束后把输出回写成 item。否则一条 `npm install` 会卡死回合。
- **mount_guard**：命令若触达 `.agents/**`（记忆/技能挂载点）直接拒绝，提示改用文件工具——否则沙箱写入会绕过 CompositeFs 的容量与越权检查。
- docker 默认 provider；`local` 默认拒绝，需 ROOSTBOT_ALLOW_LOCAL_EXEC=1 且逐命令过 ExecPolicy。
- `run_command` 必须在 `ROOSTBOT_GUARDED_TOOLS` 默认集合里（审批先行）。
- 超时要在 provider 侧终止（docker kill / sandbox stop），不能只 drop future。

## 5. 验收标准（可执行）

- 建工作区 → 起容器 → run_command 返回 exit_code/stdout/stderr
- `ls -la | head`、`cd x && npm test` 这类 shell 组合能跑
- 危险命令触发审批，拒绝后工具未执行
- 超过等待上限的命令转 job 并立即返回 job_id；worker 结束后 item 里能看到输出
- 命令里出现 `.agents/user/x` → 拒绝并提示走文件工具
- 容器超时被杀，回合能继续（工具失败回模型）

## 6. 风险与已知取舍

- 交棒机制是新东西：job 与回合的生命周期、取消语义都要定清楚（取消回合是否杀 job）。
- Daytona 无 Rust SDK，只能按 REST 抄 Python SDK 的端点；字段变更需回归。
- mount_guard 只能做字符串/路径检查，绕过（如 base64 解码后写）挡不住——文档要写明这是"防误写"不是"安全边界"。

## 7. 明确不做

- PTC（沙箱内跑模型生成的 Python）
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

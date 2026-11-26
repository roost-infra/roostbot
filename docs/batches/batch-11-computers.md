# 批次 11：电脑（Computer 产品层）

> 状态：**未开始** ｜ 契约内路由 46 条：✅ 27 ／ ☐ 19 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 10（执行面/Provider） + feat/sandbox-providers
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把"一台机器"做成用户可见的产品对象（1 台机器:N 个工作区，见 ADR 0014）：创建/启停/回收、主机器、always-on、资源档位、桌面会话、ssh 自带机、claude-code 的机器绑定。

## 2. 数据模型

- `computers(computer_id, user_id, kind, provider_ref, name, is_primary, status, resource_tier, is_always_on, root_dir, provider_config jsonb, last_activity_at, stopped_at, …)`
- 唯一索引：`(kind, provider_ref) where status<>deleted`、`(user_id) where is_primary and status<>deleted`
- `workspaces.computer_id`（0015 回填，null = 控制面本地）

## 3. 接口清单（46 条）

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
| ✅ | `GET` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:42 |
| ✅ | `POST` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:65 |
| ✅ | `DELETE` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:223 |
| ✅ | `PATCH` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:150 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/always-on` | web/src/pages/ChatAgent/utils/api/computers.ts:251 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/browser-quality` | web/src/pages/ChatAgent/utils/api/computers.ts:269 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/desktop/screenshot` | web/src/pages/Computers/desktopApi.ts:42 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/desktop/session` | web/src/pages/Computers/desktopApi.ts:31 |
| ✅ | `DELETE` | `/api/v1/computers/{computer_id}/desktop/session/{session_id}` | web/src/pages/Computers/desktopApi.ts:38 |
| ✅ | `GET` | `/api/v1/computers/{computer_id}/desktop/sessions` | web/src/pages/Computers/desktopApi.ts:25 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/desktop/takeover` | web/src/pages/Computers/desktopApi.ts:31 |
| ✅ | `GET` | `/api/v1/computers/{computer_id}/events` | web/src/pages/ChatAgent/utils/api/computers.ts:322 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/files-backup` | web/src/pages/ChatAgent/utils/api/computers.ts:284 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/make-primary` | web/src/pages/ChatAgent/utils/api/computers.ts:241 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/reconnect` | web/src/pages/ChatAgent/utils/api/computers.ts:130 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/reinstall` | web/src/pages/ChatAgent/utils/api/computers.ts:112 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/spec` | web/src/pages/ChatAgent/utils/api/computers.ts:181 |
| ✅ | `GET` | `/api/v1/computers/{computer_id}/ssh` | web/src/pages/Computers/desktopApi.ts:47 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/start` | web/src/pages/ChatAgent/utils/api/computers.ts:93 |
| ✅ | `POST` | `/api/v1/computers/{computer_id}/stop` | web/src/pages/ChatAgent/utils/api/computers.ts:141 |
| ✅ | `GET` | `/api/v1/computers/{computer_id}/storage` | web/src/pages/ChatAgent/utils/api/computers.ts:298 |
| ✅ | `GET` | `/api/v1/computers/providers` | web/src/pages/ChatAgent/utils/api/computers.ts:51 |
| ✅ | `GET` | `/api/v1/computers/ssh/key` | web/src/pages/ChatAgent/utils/api/computers.ts:327 |
| ✅ | `POST` | `/api/v1/computers/ssh/pairings` | web/src/pages/ChatAgent/utils/api/computers.ts:354 |
| ✅ | `GET` | `/api/v1/computers/ssh/pairings/{token}` | web/src/pages/ChatAgent/utils/api/computers.ts:364 |
| ✅ | `POST` | `/api/v1/computers/ssh/pairings/{token}/connect` | web/src/pages/ChatAgent/utils/api/computers.ts:378 |
| ✅ | `POST` | `/api/v1/computers/ssh/probe` | web/src/pages/ChatAgent/utils/api/computers.ts:341 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-control` | web/src/pages/ChatAgent/utils/api/sandbox.ts:93 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-navigate` | web/src/pages/ChatAgent/utils/api/sandbox.ts:121 |
| ☐ | `POST` | `/api/v1/workspaces/{workspace_id}/sandbox/browser-view` | web/src/pages/ChatAgent/utils/api/sandbox.ts:65 |
| ☐ | `GET` | `/ws/v1/computers/{computer_id}/desktop` | web/src/pages/Computers/useDesktopSession.ts:123 |
| ☐ | `GET` | `/ws/v1/market-data/aggregates/{market}` | web/src/pages/MarketView/utils/api.ts:29 |
| ☐ | `GET` | `/ws/v1/market-data/status` | web/src/pages/MarketView/hooks/useMarketDataWS.ts:250 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- provider 层只实现"机器从哪来"；computer 是产品对象，两者不能混（见 ADR 0014）。
- `provider_ref` / `provider_config` 是内部字段，**任何响应都不得回显**（含凭据引用）。
- 主机器唯一；切换 primary 用 CAS，不是先删后建。
- always-on 按人计数并受 tier 限制；超限 409 `always_on_quota`。
- 回收（stop/archive）不删卷；`delete` 才是销毁，且要先解绑工作区。
- 桌面（noVNC/截图）放到 11b，先做生命周期与文件/exec。

## 5. 验收标准（可执行）

- 建机器 → 建工作区（落在该机器）→ 读写文件走 provider 而非本地路径
- 同一供应商沙箱不能绑两台机器（唯一索引）
- stop 后 start，工作区文件仍在
- 切换主机器后，新工作区默认落在新主机器

## 6. 风险与已知取舍

- provider_ref 的生命周期与供应商侧可能漂移（沙箱被平台回收），需要 reconcile。
- 桌面相关依赖 noVNC 与端口代理，成本独立评估。

## 7. 明确不做

- 机器组（一用户多机并行）
- 跨机器迁移工作区（move 另算）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

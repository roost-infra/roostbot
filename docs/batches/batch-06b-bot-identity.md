# 批次 06b：bot 身份层（对齐 dsalpha）

> 状态：**未开始** ｜ 契约内路由 0 条：✅ 0 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 6（bots/rooms/dm）+ 批次 3（审批）+ 批次 8b（记忆范围）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把 bot 从"产品对象"补成 dsalpha 的**会话层身份**：bot 拥有 persona/model/tools/approval/memory_scopes，线程挂在 bot 上，每个回合由 resolver 决定"以谁的身份跑"。（dsalpha `112_bots_rooms.py` 头注释：the identity layer over threads。）

## 2. 数据模型

- bots 补列：workspace_id, persona, avatar, provider, skills, tools_allow, tools_deny, approval, memory_scopes, status, primary_thread_id, created_by
- threads.bot_id（可空；回填：每个工作区一个 analyst，Home 归 Chief of Staff）

## 3. 接口清单（0 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| — | — | （本批路由尚未进入契约） | — |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- **resolver 是每回合入口**：线程有 bot 用它；否则用工作区默认 bot；Home 用懒创建的 Chief of Staff；都没有 → None（legacy 行为，不报错）。
- bot 决定回合的 model / ToolSurface（allow/deny）/ 审批档（ask|edits|auto|full）/ 记忆范围，**不是只挂在列表里给人看**。
- `status = paused` 时发送 409 `bot_paused`，线程仍可读（照 dsalpha resolver 的语义）。
- legacy 线程第一次被读到时**盖一次** bot_id，之后不再写（避免每回合一次写）。
- tools_allow 为空 = 不限制；非空 = 只允许这些；tools_deny 永远优先。
- approval 档位映射到现有 ApprovalGate：ask=全部 guarded 工具都要批，edits=只批写，auto/full=不批。

## 5. 验收标准（可执行）

- 新建线程后 threads.bot_id 非空且指向该工作区默认 bot
- PATCH bot 改 model → 下一回合真的用新模型
- tools_deny 含 write_file → ToolSurface 里没有它
- approval=full → 写文件不产生审批 item；approval=ask → 产生
- paused bot 的线程发送 → 409 bot_paused，GET 仍 200
- 老线程（无 bot_id）首次读取后被盖一次，第二次不再写

## 6. 风险与已知取舍

- 回合装配被 bot 覆盖后，模型不可变语义要重新表述：线程的 model 与 bot 的 model 谁优先要写清。
- 审批档位从全局配置迁到 bot 级，会影响既有 ROOSTBOT_GUARDED_TOOLS 的行为。

## 7. 明确不做

- 真实 SubAgentSpawner（批次 6c）
- bot 市场

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

# ADR 0047：技能工具门控（S3）

- 状态：**接受（Accepted）**
- 日期：2026-12-01
- 关联：#93、#63（阶段三）、#92（S2 读触发）、ADR 0032（工作区工具面）
- 代码：`crates/roostbot-api/src/platform_skills.rs`、
  `crates/roostbot-api/src/conversation.rs`

## 0. 一句话

平台技能声明 `gated_tools`（未加载不可见）与 `switched_tools`（默认装载、技能停用即移除），
工具仍然**预注册**，只在回合装配期按线程 `skills_loaded` 与本回合可用技能集合裁剪
`ToolRegistry`——下一回合生效，不逐个条件注册。

## 1. 背景

S2（#92）已经在线程设置里持久化"读过哪些 `SKILL.md`"，但工具面还没有消费它：
`draw_chart_annotation` / `manage_chart_annotations` 一直对所有回合可见。dsalpha 的
语义是"读到 SKILL.md 之后才把该技能的工具加进工具面"（`docs/design/skills-alignment.md`）。

## 2. 决策

- `PlatformSkill` 增加两个 `&'static [&'static str]` 字段：`gated_tools` 与
  `switched_tools`。首批只有 `chart-annotation` 声明，两个字段都指向
  `draw_chart_annotation` / `manage_chart_annotations`。
- 可用技能集合直接复用 `sync_session_system` 已经算出的清单（停用、遮住、`bots.skills`
  白名单都已应用）；已加载集合 = `ThreadSettings.skills_loaded` ∪ 本轮消息级技能。
- 裁剪点：身份窄化（`TurnTools::narrow`）之后、MCP direct 工具并入之前。direct 工具
  即使同名也不是平台技能声明的工具，不能被误删。
- `sync_session_system` 返回 `None`（清单没算出来）时**不门控**：技能服务不可用
  不能被误判成"全部停用"，保持升级前的工具面。

## 3. 代价

- 每回合装配多读一次线程（`skills_loaded`）。装配链路本来就有 `turn_workspace_fs` /
  `skill_catalog::for_thread` 两次同类读取，这一条不改变数量级。
- 工具面与技能清单必须来自同一份可用集合；两处分别计算会漂移，因此以
  `sync_session_system` 的返回值为唯一依据。

## 4. 何时重估

- 需要"读完 SKILL.md 在**同一回合**内就出现工具"（当前是下一回合生效）时；
- 需要把门控下沉到引擎的 `ToolSurface` 快照、让所有 harness 共用时；
- #309 统一子代理工具面后，装配点若移动，本 ADR 的裁剪位置要跟着重估。

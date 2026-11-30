# 设置语义收口（issue #26）

> 目标：**每个设置要么有消费者，要么 UI 明说"仅保存"**。本文记录每个字段
> 的存储位置、消费者、状态与判定理由；新加设置时请在同一张表里补一行。

## 结论先行

| 设置 | 结论 |
|---|---|
| 投资画像（`risk_preference` / `investment_preference` / `agent_preference`） | **生效**：每回合注入会话级系统提示词 |
| Bot 审批四档（`bots.approval`） | **生效**：工具级 + 动作级审批都由它覆盖部署默认 |
| Bot 技能 / 记忆范围（`bots.skills` / `bots.memory_scopes`） | **生效**：回合内裁剪提示词与 `.agents/*` 挂载点（此前 UI 文案误标"仅保存"） |
| 微信通道 | **未配置**：上游没配时设置页显示"未配置"，不是可打开的开关 |
| `voice_input_enabled` | **生效**：前端输入框据此保留麦克风（浏览器 Web Speech 支持时） |
| `artifact_comment_enter` / `artifact_answers` | **生效**：前端评论框 / 发送上下文消费 |
| `artifact_comment_destination` | **生效**：服务端 `GET /artifacts/{id}/destinations` 按它解析 `default` |

## 字段表

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:b4c376c298c2dc23869c67ee11267f55193073eba92b5ecccf849957e73832b6 -->

| 字段（存储位置） | 谁消费 | 状态 | 说明 |
|---|---|---|---|
| `risk_preference.risk_level` | `roostbot-api/src/investing_profile.rs` → `conversation::sync_session_system` | 生效 | 风险偏好 |
| `investment_preference.investor_type` / `experience` / `horizon` / `markets` / `asset_classes` / `help_with` / `approaches` / `styles` / `sectors` / `brokerages` | 同上 | 生效 | 研究口径与选股偏好 |
| `agent_preference.research_depth` / `proactivity` / `output_format` | 同上 | 生效 | 回答深度、主动性与形式 |
| `agent_preference` 的其它键（设置页 "Instructions"） | 同上（"补充说明"段） | 生效 | 标量 / 字符串数组，限 8 条、每条 240 字 |
| `bots.approval` = `ask` | `bot_resolver::guarded_tools` + `bot_resolver::guarded_actions` | 生效 | 部署 guarded 工具 + 全部动作分类都要批 |
| `bots.approval` = `edits` | 同上 | 生效 | 默认 guarded 工具（`publish_artifact` 等）+ 全部动作分类 |
| `bots.approval` = `auto` | 同上 | 生效 | 工具级不批；结构性动作（建/删工作区、删会话、交棒）仍批 |
| `bots.approval` = `full` | 同上 | 生效 | 工具与动作都不批（沙箱/执行策略仍在工具内部生效） |
| `bots.skills` | `conversation::turn_skill_prompt` + `turn_workspace_fs` | 生效 | 空 = 全部已启用技能 |
| `bots.memory_scopes` | `conversation::turn_workspace_fs` | 生效 | 空 = 不限制 |
| `workspace_tool_settings.settings`（`enabled_tools` / `disabled_tools` / `enabled_mcp_servers` / `tool_exposure_mode`） | `tool_surface::apply` → `conversation::spawn_run` | 生效（下一回合） | 工作区级工具面裁剪与描述压缩；没有行 = 不裁剪 + `detailed`；读取失败 = 本回合无工具（ADR 0032） |
| `other_preference.auto_approve_handoffs` | `approval_broker::UserPreferenceApprovals` | 生效 | 严格布尔 `true` 才放行交棒 |
| `other_preference.auto_approve_workspace_creation` | 同上 | 生效 | 严格布尔 |
| `other_preference.voice_input_enabled` | `apps/web/src/components/ui/chat-input.tsx` | 生效（前端） | 只在浏览器支持语音时显示麦克风；依赖 Web Speech API |
| `other_preference.artifact_comment_enter` | `apps/web/src/pages/ChatAgent/components/viewers/html/comments/CommentComposer.tsx` | 生效（前端） | 回车 = 入队 / 立即发送 |
| `other_preference.artifact_answers` | `apps/web/src/pages/ChatAgent/components/artifactComments/sendContext.ts` | 生效（前端） | 完整回答放聊天 / 评论下 |
| `other_preference.artifact_comment_destination` | `routes/artifacts.rs::list_destinations`（`default.rule`/`default.thread`） | 生效 | beside / creator / new 三种解析；binding 优先 |
| `channel` 微信（部署配置） | `integrations/wechat.rs::status` | 未配置时只读 | status 回 `configured:false`，设置页显示"未配置" |
| `model_preference` / `theme` / transcript 显示项 | 前端 | 生效（前端） | 不属于服务端语义 |
| `other_preference.locale` | 写：`apps/web/src/hooks/useLocaleChoice.ts` / `pages/Settings/panels/GeneralPanel.tsx`；读：`hooks/useUser.ts` | 生效（前端） | `PUT /users/me` 服务端持久化；合法值 `en` / `en-US` / `zh` / `zh-CN`，非法 → 400；前端 `auth/sync` 故意不带 locale（见 `docs/design/user-profile.md`） |
| `other_preference.timezone` | `conversation::sync_session_system`（会话时区段）+ `apps/web/src/hooks/useHomeTimezone.ts` | 生效 | Settings 写（`PUT /users/me`）；`auth/sync` 只补缺，不覆盖显式值 |
| `other_preference.onboarding_completed` / `personalization_completed` | `apps/web/src/pages/Onboarding/OnboardingProvider.tsx`、`pages/ChatAgent/components/ChatView.tsx` | 生效（前端） | 显式布尔优先；缺省回退 dsalpha onboarding 标记 / `has_api_key`（#237） |
| `trading_permission.level` | `UserStore` → 交易域 | 生效（读路径） | 交易域工具还没接入；不在本 issue 范围 |

<!-- /coderabbit-ai-generated:v1 -->

## 投资画像注入（issue #26 ①）

### 形状

代码里**没有** `investing_profile` 顶层键。实际写入形状是 onboarding
（`apps/web/src/pages/Onboarding/welcome/profile.ts::profileRow`）保存的三段：

```json
{
  "risk_preference":       { "risk_level": "growth" },
  "investment_preference": { "markets": ["us", "hk"], "styles": ["value"] },
  "agent_preference":      { "research_depth": "adaptive", "output_format": ["markdown"] }
}
```

### 落点

`conversation::sync_session_system`（每回合、本轮 `user` item 之前）：

1. 读线程 owner 的 `user_preferences`；
2. `investing_profile::render` 纯函数渲染成一段 `## 用户投资画像`；
3. 拼接 `基础提示 + 画像 + 技能清单` 为**一条**会话级 system；
4. 与 `ThreadSettings.skills_hash`（现在记的是整条 system 的 hash）比较：
   - 没变 → 不写库，请求前缀逐字节不变；
   - 变了 → 追加一条 in-history `system_message`，会话头部永不改写。

### 纪律

- **稳定**：固定字段、固定顺序、固定中文标签；同样的偏好永远同样字节。
  这是前缀缓存的硬前提（见 `docs/design/prefix-cache.md`）。
- **未设置不注入**：画像为空时只渲染基础提示，不写空小节。
- **改偏好才变化**：第一次注入后，同一份偏好再跑多少回合都不会追加。
- **读失败跳过**：偏好读失败不写"无画像"的头部（存储抖动不能被误记成用户选择）。
- **有界**：自由文本折叠空白、去控制字符、截断；补充说明最多 8 条、每条 240 字。

### 测试

- `investing_profile::tests::*`：空 payload、固定顺序、同输入同字节、旧形状、
  自由文本折叠/截断、未设置字段不出现、补充说明不与专门行重复。
- `system_prompt::tests::profile_sits_between_base_and_skills` /
  `empty_profile_does_not_change_the_render`：拼接顺序、空画像不改变旧输出。
- `conversation::tests::investing_profile_is_injected_and_only_appended_on_change`：
  没设置 → 不注入；设置后 → 进 system；同一偏好不追加；改偏好只追加一条。

## Bot 审批四档（issue #26 ②）

此前 `guarded_tools` 已经按档位覆盖工具名单，但**动作级** `guarded_actions`
永远读部署配置，所以 `full` 仍会为删工作区 / 删会话 / 交棒弹卡。本次把动作级
也接上同一档位（`bot_resolver::guarded_actions(bot)`）：

| 档位 | 工具审批（`guarded_tools`） | 动作审批（`guarded_actions`） |
|---|---|---|
| `ask` | `ROOSTBOT_GUARDED_TOOLS` ∪ 默认集合 | 部署配置（默认五类全问） |
| `edits` | 默认集合（`publish_artifact`；本地执行面再加命令/代码） | 部署配置 |
| `auto` | 空（不批工具） | 部署配置 |
| `full` | 空 | 空（全放行） |

- **为什么 `auto` 不清空动作**：`auto` 的 UI 语义是"自动批准更多**工具**"，
  结构性 / 不可逆动作仍应有人点头；要全部不问请选 `full`。
- **审批关掉 ≠ 策略关掉**：`full` 只是不问人，`ExecPolicy` / `SandboxPolicy`
  仍在工具内部拒绝越界操作（测试
  `full_approval_skips_the_gate_but_not_the_policy`）。
- 没有 bot 的 legacy 回合按部署默认，不因缺少身份而放宽。

## 仅保存清单

- ~~`other_preference.artifact_comment_destination`~~：issue #239 起**生效**，
  服务端 `GET /api/v1/artifacts/{id}/destinations` 读它解析默认目标（binding
  优先；creator 不可用时退 beside），见 `docs/contracts/artifacts.md` §3.1。
- 微信不是"仅保存"：它根本没有可写的服务端开关，只有部署级上游配置；未配置时
  设置页显式说明缺什么，不提供假开关。

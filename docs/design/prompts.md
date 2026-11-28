# 会话系统提示（system prompt）的拼装与稳定性

> 代码：`crates/roostbot-api/src/system_prompt.rs`（纯函数渲染）+
> `crates/roostbot-api/src/conversation.rs::sync_session_system`（落库与追加）。
> 相关：`docs/design/prefix-cache.md`（T8b 头部不变量）、issue #57（Bot 身份）。

## 一条 system，固定顺序

会话 system 拼成**一条**文本，作为线程的第一条 `system_message` item 落库，投影时
置于请求最前。拆成多条会让"某一段变了就整段前缀失效"变成多处失效点；一条
system 是前缀缓存的前提（见 `docs/design/prefix-cache.md`）。

渲染顺序是契约：

| 顺序 | 小节 | 来源 | 缺席时 |
|---|---|---|---|
| 1 | 基础提示 | `system_prompt::base()` 常量 | 永远存在 |
| 2 | **Bot 身份** | 本轮命中的 `Bot.name` / `role` / `persona` | 无 bot（legacy 线程）→ **整段跳过** |
| 3 | 投资画像 | 线程 owner 的用户偏好 | 没设置 → 整段跳过 |
| 4 | 技能清单 | 本 workspace / user 的已启用技能 | 没有技能 → 整段跳过 |

由 `system_prompt::render_with_profile(identity, profile, skills)` 渲染；三处缺席都
**不产生空小节**（不写"没有画像"这类占位文本）。

## 身份段的格式

```
你的身份：<name>（<role>）
<persona 正文>
```

- `name` / `role` 来自这一轮命中的 bot（`bot_resolver::resolve_turn_bot` 的结果：
  线程带的 bot → 工作区默认 analyst → Home 的 CoS → 无）。
- `persona` **原样**放进去（只去首尾空白，不做模板替换、不做 markdown 重写）；
  首尾空白去掉后为空 → **只留名字那一行**，不产生空行。
- role 为空时退化为 `你的身份：<name>`，不生成空括号。
- 名字为空视同没有身份（HTTP / resolver 正常路径不会发生，只是防御）。
- persona 是用户可控文本，按普通提示词内容处理；不要把密钥 / 凭据写进 persona。

身份段紧跟基础提示：先告诉模型"你是这个工作区里的智能体"，再告诉它"这一轮以
谁的身份说话"，然后才是用户画像与能力清单。

## 稳定性约束（前缀缓存）

1. **纯函数**：同样的 (identity, profile, skills) 永远渲染出同样的字节。不写时间戳、
   UUID、文件大小、hash 或任何每次请求都会变的东西。
2. **同一身份不重复追加**：`sync_session_system` 每回合都重建文本，但只有整条
   system 与上次不同才写库。同一 bot 的连续回合 system 逐字节相同。
3. **变化只追加，不改头部**（T8b）：会话级头部一旦写下就**永不改写**。Bot 身份 /
   persona / 画像 / 技能清单变化时，在历史里（本轮 user item 之前）**追加**一条
   新的 `system_message`；旧前缀仍然有效，缓存不会整段失效。
4. **无 bot 的 legacy 线程字节不变**：不注入身份段，渲染结果与引入身份之前完全
   一致（回归测试断言 `render(None)`）。
5. **比较字段**：`ThreadSettings.skills_hash` 名字沿用历史，但 hash 的是**整条
   会话 system**（基础提示 + 身份 + 画像 + 清单）。它是快速路径；历史里最后一条
   `system_message` 的正文是 hash 丢失时的字节兜底。两者任一匹配就视为"没变"。
6. **读失败不写**：用户偏好读失败时本回合整轮跳过 system 更新（不能把"读不到"
   当成"没有设置"写进头部）；工作区 / 技能读不到时同理不追加清除消息。

## 测试锚点

- `system_prompt.rs`：身份段格式（name + role + persona、空 persona 只留名字）、
  顺序（基础 → 身份 → 画像 → 清单）、无身份时与旧字节一致、纯函数。
- `conversation.rs::bot_identity_is_injected_and_only_appended_on_persona_change`：
  真实落库链路——首条头部不被改写、同一身份不追加、改 persona 只追加一条。
- `apps/server/tests/bot_identity.rs::thread_system_message_exposes_the_bot_identity`：
  `GET /threads/{id}` 里能读到带身份的 `system_message`；`legacy_thread_system_has_no_identity_section`
  锁住无 bot 线程的旧字节。

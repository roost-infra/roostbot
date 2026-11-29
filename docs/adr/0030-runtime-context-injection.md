# ADR 0030：运行时上下文进会话 system，每回合的绝对时间单独追加

- 状态：**接受（Accepted）**
- 日期：2026-11-29
- 关联：#188、#57（Bot 身份进 system）、#26（投资画像）、T8b（会话头部不变量）、
  ADR 0003（真相是 items）
- 代码：`crates/roostbot-api/src/runtime_context.rs`、`system_prompt.rs`、
  `conversation.rs::sync_session_system`、`apps/server/tests/bot_identity.rs`

## 背景

dsalpha 每回合用 `runtime_context` 中间件注入 workspace 块、时间/时区规则、
memory 索引与 scratchpad 说明；roostbot 的会话级 system 只有「基础提示 → Bot
身份 → 投资画像 → 技能清单」。模型因此不知道"现在是什么时候""我在哪个工作区"
"我的记忆索引里有什么"。

难点只有一个：**同一段内容有两种生命周期**。

- 工作区名称/描述/根路径、时区、`memory.md` 索引、任务目录约定：**很少变**；
- 当前时间：**每回合都变**。

会话头部（第一条 `system_message`）是前缀缓存的地基：它写一次就永不改写，内容
变化一律**追加**一条新的 in-history system，`ThreadSettings.skills_hash` 记的是
"上一份整条 system"的 hash。把绝对时间直接写进这段，hash 每回合都变，于是每回合
都要把 4KB 的完整 system 重新追加一遍——缓存前缀没坏，但上下文被时间戳灌满。

## 决策

**拆成两种生命周期，各走各的通道。**

1. **稳定段**进会话 system 的 `runtime_context_data` 段（issue #194 组件化之后
   的注册表位置：`基础提示 → 记忆规则 → 引用规则 → 输出规则 → 运行时上下文 →
   Bot 身份 → 投资画像 → 技能清单`）：
   工作区块（名称/描述/根路径）、时区名 + 相对日期规则、两层 `memory.md` 的正文
   （单份上限 32k 字符）、任务目录约定。它受 `skills_hash` 门控：
   内容不变 ⇒ 头部一个字节都不动；变了 ⇒ 追加一条（工作区改名、记忆索引更新
   都走这条路）。
2. **每回合的绝对时间**单独追加一条 `ItemKind::SystemMessage`，正文以
   `[System context update]` 开头（该标记已在
   `roostbot_agent::prefix_diag::EPHEMERAL_MARKERS` 里，前缀诊断不会把它算进
   稳定前缀）。它**不受 hash 门控**：同一分钟内的重复同步与最后一条 system 逐
   字节比较，相同就不写。

这也是 dsalpa 的结论：基线在回合边界冻结、逐字节重渲染；每回合的事实写成一条
durable 行（`middleware/runtime_context/turn.py`：「every line is a fact rather
than a countdown」）。追加在历史尾部不会让已缓存的前缀失效，这正是 T8b 追加语义
的用途。

一个配套细节：`skills_hash` 丢失时的**文本兜底比较**必须跳过时间戳
（`last_system_message(thread_id, Some(STAMP_MARKER))`）。时间戳同样是
`system_message`，把它当成"上一份注入正文"会让下一回合以为头部变了，把整条稳定
system 重复追加一次。存储层不认识 prompt 标记——前缀由调用方传进去。

配套的两条纪律：

- **只注入索引**：`memory.md` 的正文进提示词，它指向的细节文件永不自动读——读文件
  是模型的动作。空文件/缺失 ⇒ 整段不写，不留空标题。
- **读不到 ≠ 没有**：索引文件读失败（权限/IO）只跳过那一层并记日志，绝不渲染成
  "这层没有记忆"；用户偏好读失败仍然整轮不写 system（沿用 #26 的既有语义）。

## 代价

- 每回合历史里多一条小 system（`当前时间 + 时区 + 一句规则`，约 120 字节）。
  长线程上由压缩与投影窗口收口，不进头部。
- 稳定段每天跨一次零点会因为规则里**不含**日期而完全不动；时区/工作区描述/索引
  变化各追加一条，与技能清单变化同一路径。
- 记忆索引有两种拼写（`.agents/user/memory.md` 与 dsalpha 的
  `.agents/user/memory/memory.md`）。读取时按候选列表逐个试，注入时用**真正读到
  的那一条**路径，不猜、不重写用户文件。只认**挂载点根目录下**的文件：先
  `canonicalize` 再要求仍在根内，符号链接逃出挂载点一律当"这一层读不到"——注入器
  的边界不许比文件工具更宽。
- **已经注入的文本不会因为后来收窄 `bots.memory_scopes` 而消失**：它已经在那条
  永不改写的头部里（与 persona / 画像同一条既有性质）。收窄只影响**之后**注入的
  内容；要彻底收回必须换线程。

## 何时重估

- 如果确实需要"每回合的时分秒"以外的更多易变事实（例如持仓快照计数），先看是不
  是应该做成**工具**（现取）而不是注入；
- 如果历史里的小 system 积累到影响成本（例如每线程上百条时间戳），把它们在压缩时
  合并成一条"最近一次时间戳"；或者在投影层只保留最后一条；
- 如果 provider 侧出现"多条 system 中间插入"的兼容问题，退回"时间戳并入本轮尾部
  user 消息"的 carrier 形态（dsalpha 的 fallback）。

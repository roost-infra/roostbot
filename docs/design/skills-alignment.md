# Skill 层完整对齐（T7a / T7b）

> 目标：agent 能**自己装 skill**（在沙箱里写文件），平台能把它们**发现、列出、保留**，
> 并且 skill 能携带多文件、斜杠命令、工具白名单。

## dsalpha 的实现（读代码后的结论）

### 存储：`user_skills` 表（真相在 DB，不在文件）

```sql
user_skills(
  user_id, workspace_id NULL,     -- NULL = 用户级
  name, command,                  -- command = 斜杠命令别名（创建后以列为准）
  description, license, frontmatter jsonb,
  allowed_tools jsonb,            -- 该 skill 允许/需要的工具
  enabled, confirmed,             -- confirmed = 用户确认后才生效
  plugin_id, plugin_skill_dir,    -- 来自插件时记溯源
  content_hash,
  archive_key TEXT, archive_blob BYTEA, file_count,
  CHECK ((archive_key IS NULL) <> (archive_blob IS NULL))   -- 有行必有字节
)
```

最后那个 CHECK 的理由写在注释里：**"a row with no retrievable bytes would advertise
a skill in the manifest that can never be materialized"**——行存在但字节取不到 =
前端列出一个永远装不上的 skill。

### 下发：`.agents/skills/<name>/` + 两个索引文件

```
.agents/skills/
  <name>/SKILL.md  (+ references/ scripts/ assets/)
  .skills_manifest.json     ← 模块级清单（增量同步用：size+mtime/hash）
  skills-lock.json          ← 所有权与版本（owner / sourceType / sync.linkedSkillId / confirmed）
```

### 三种 skill 来源，**所有权决定能否删除**

| 来源 | lock 标记 | 同步行为 |
|---|---|---|
| 平台 skill | `owner=platform` | 可替换/裁剪（本仓库的 45 个内置技能**不物化**，见 `skills.md`） |
| 服务端管理的用户 skill | `owner=user, sourceType=langalpha-user` | 可替换/裁剪（DB 是真相） |
| **agent 自己装的** | `owner=user, sourceType≠langalpha-user` | **永不替换、永不删除** |
| 双向同步（linked） | `sync.linkedSkillId` 有值 | 只有 reconciler 能写 |

`lock.py:27` 原文：

> Installed by the agent inside the sandbox — **no server-side source of truth, so the sync may
> never replace or remove it**.

### 消费：skill 不是工具，是"读完才加载"

`middleware/skills/middleware.py:1-12`：

> The agent loads a skill by **reading its SKILL.md with the `Read` tool**; the middleware
> detects the read and **silently loads the skill's tools**.
> A stack with a runtime-context baseline freezes the manifest once per turn.

也就是：`SKILL.md` 里写 "读我之后你就能用 X 工具"，中间件在 `awrap_model_call` 里按
"已加载的 skill"过滤工具面。

## 我们的现状

| 项 | 状态 |
|---|---|
| `skills` 表（name/content/scope/enabled/source_plugin） | ✅ 批次 8b |
| `.agents/skills/<name>/SKILL.md` 只读投影 | ✅ |
| 停用即不可见（`enabled=false` 过滤） | ✅ |
| **多文件 skill（references/scripts）** | ❌ 只有单条 content |
| **`command` 斜杠别名** | ❌ |
| **`allowed_tools`** | ❌ |
| **`confirmed`** | ❌ |
| **agent 自装 + lock + 永不删除** | ❌（我们只读投影） |
| **`.skills_manifest.json` / `skills-lock.json`** | ❌ |
| `POST /skills/{name}/move` | ❌ 501 |
| `GET /skills/limits` | ✅ |
| 上传 zip | ❌（只有 JSON content） |
| 读触发加载（线程级 `skills_loaded`） | ✅ S2（issue #92） |

## T7a：存储与物化（本批）

1. **schema**（迁移 `0031_skill_files.sql`）：
   `skills` 加 `files jsonb`（path→text，上限 64 文件 / 1 MiB）、`entry_path`（默认 `SKILL.md`）、
   `content_hash`、`file_count`、`command`、`allowed_tools jsonb`、`confirmed`。
   保留旧 `content` 列作单文件兼容（读时 `files` 为空则用 `content`）。
2. **物化**：写整棵目录 + `.skills_manifest.json`（name→hash）+ `skills-lock.json`
   （`owner`/`sourceType`/`confirmed`/`version`）。
3. **agent 自装发现**：扫描 `<ws>/.agents/skills/*/SKILL.md`，
   不在 DB 也不在 lock 的 → 标 `owner=user, sourceType=agent`，**写进 lock**，
   API 列表里 `source: "agent"`；**同步永不删除它们**。
   **lock 丢失/损坏的恢复口径**：lock 是派生索引，不是真相；归属只认**可信的持久
   记录**。`.roostbot/skills-sync.json` 里保存同一份所有权快照 + 每个托管目录上次
   物化的文件路径 + 上次提交的可见清单。lock 文件丢失/损坏时用它恢复；恢复条目只有
   在**实际物化目标**（不是"扫描到的技能目录"）**严格**等于快照文件集——额外
   `.git*` / `__pycache__` / 符号链接等非普通文件都算未知——且内容 hash 与
   `computedHash` 一致时，才允许按托管覆盖/删除；否则保留目录、改记 agent 自装并
   报告 `collisions`（冲突目录正文读不出来也算保护成功，不让整次同步失败）。快照
   路径与 `computedHash` 必须是同一次物化的结果（停用等场景沿用上一份），否则会
   误判。快照也没有（旧 state 或 state 也丢了）→ 同样保守保护。快速路径返回**已
   提交**的可见清单，不从 DB 行重新推断。**不**靠"内容碰巧与 DB 相同"推断归属
   （内容相同的 agent 自装被认领，会被后续 DB 更新覆盖/裁剪，违反 agent 技能永不
   替换的约束）。
4. **路由**：`POST /skills` 支持 multipart zip 与 JSON（content 或 files）；
   `GET /skills/{name}/content` 返回整棵文件树；`POST /skills/{name}/move` 实现；
   `GET /skills/limits` 返回真实上限。
5. **prompt 清单**：回合开始把"可用 skill 清单（name + description）"注入系统提示
   （一次/回合，冻结），让模型知道有哪些可读。

## S2：读触发加载（issue #92）

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:873daeae04f1b308380924b98b9c561e2ac084030ad1ee0a072df76892a3e4b3 -->

- **触发**：回合内 `read_file` 成功读取根目录相对路径 `.agents/skills/<name>/SKILL.md`
  （折叠 `.` 和重复分隔符，匹配实际挂载点与入口拼写；拒绝绝对路径与额外前缀）→
  `SkillsReadMiddleware` 在 `after_tool` 里按**本回合清单**校验规范化后的技能名
  （未知 / 停用 / 被 bot 白名单排除的名字不记），同一回合内同名只回调一次。

<!-- /coderabbit-ai-generated:v1 -->
- **持久化**：`ThreadSettings.skills_loaded: Vec<String>`（规范名 = 小写目录名）。
  存储层是 JSONB **合并**写 + 去重：不覆盖 `model` / `skills_hash` 等其它设置，
  线程级而不是回合级，冷启动 / 重连 / 后续回合从设置读回。
- **呈现**：下一回合渲染清单时标「已加载」，正文**不重复注入**（正文已经在读过
  那次 `read_file` 的 tool result 里）。标注改变渲染字节 → 沿用 T8b 的
  hash/追加语义（头部不改写，恰好追加一条 in-history system）。
- **不做**：工具门控 `gated_tools` / `switched_tools` 与 `preload_skills` 留给
  #93（S3）；`load_skill` 仍按名字取正文，不参与读触发计数。

## T7b：动态工具加载（后续）

`allowed_tools` 的语义是"读了这个 skill 之后，工具面多出/限定为这些"。
它要求引擎在**工具调用后**检查"是否读了某个 skill 的 SKILL.md"，并在下一步扩展工具面。
我们的 `ToolSurface` 是每步快照，扩展点清晰，但要等 MCP/插件工具落地后才有实际效果——
所以 T7b 排在 T7a 之后。

## 明确不做（v1）

- 双向同步 reconciler（agent 改 skill 回写 DB）——只做"发现 + 不删除"；
- 对象存储（archive_blob）——我们 Postgres 内联，上限 1 MiB；
- skill 市场（`marketplace` 那条已归批次 12b）。

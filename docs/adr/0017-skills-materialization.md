# ADR 0017：技能多文件存 DB，物化到 `.agents/skills/`，agent 自装永不删除

- 状态：**已采纳（T7a）**
- 日期：2026-11-27

## 背景

批次 8b 的技能只有一条 `content`：多文件技能（`references/`、`scripts/`）没法表达，
`.agents/skills` 也只是 `SkillFs` 的只读投影，磁盘上什么都没有。dsalpha 的做法相反：
真相在 `user_skills` 行（+ 归档字节），沙箱里的 `.agents/skills/<name>/` 是**物化产物**，
并且 agent 可以在沙箱里**自己装技能**——那种内容没有服务端来源，同步必须永不覆盖、永不删除
（`middleware/skills/lock.py`：*no server-side source of truth, so the sync may never replace
or remove it*）。

我们要同时拿到两件事：多文件 / 斜杠命令 / 工具白名单的表达力，以及"agent 自装的技能
能被发现且不会丢"。

## 决策

1. **一行技能 = 一整棵目录**：`skills.files jsonb`（path → text），`entry_path` 默认
   `SKILL.md`，`content_hash` 是整棵树的内容地址，`file_count` 供列表用。
   旧 `content` 保留：`files` 为空时回退到单文件正文（插件 fan-out 与老行都不用迁移）。
2. **不做对象存储**：单技能 ≤ 64 文件 / 1 MiB，Postgres 内联（jsonb）一次行读就够；
   对象存储会把 dsalpa 用
   `CHECK ((archive_key IS NULL) <> (archive_blob IS NULL))` 禁止的"行在、字节取不到"
   变成一种新的失败模式。上传 zip 只在入口瞬时存在（线上限 2 MiB），解包后仍存 jsonb。
3. **物化到磁盘**（`skills_sync`）：`<workspace>/.agents/skills/<name>/` 整棵树 +
   `.skills_manifest.json`（`name → hash`，只含 `enabled` 的技能）+ `skills-lock.json`
   （`owner` / `sourceType` / `confirmed` / `version` / `computedHash`，照 dsalpa
   `SkillLockEntry`）。同步幂等（hash 相同、文件都在就跳过），每回合开始跑一次，
   `POST /workspaces/{id}/skills/sync` 显式触发。
4. **所有权决定生死**：
   - `owner=user, sourceType=langalpha-user`：DB 是真相，可替换 / 可删除；
   - `owner=user, sourceType≠langalpha-user`（agent 自装）：**没有 DB 来源，永不替换、
     永不删除**——判据只有 `skills_sync::is_agent_installed` 一处，清理与"不要覆盖"共用；
   - `sync.linkedSkillId` 存在（双向同步）：reconciler 是唯一写者，普通同步不碰。
5. **停用 ≠ 删除**：`enabled=false` 时目录留在磁盘、从 manifest 去掉（模型看不见），
   重新启用不需要重新上传；只有 DB 行没了才清理目录。
6. **文件投影合并两个来源**：`SkillFs` 读 DB 的 `files`（多文件），启用
   `with_agent_root` 后按 lock/磁盘发现合并 agent 自装技能；挂载点仍然只读
   （写走 `/api/v1/skills`，agent 自装走沙箱 shell）。
7. **prompt 只注清单**：每回合开始把 `name + description` 渲染成一段固定文本插到系统
   提示前，不含正文 / 时间戳 / 大小——每回合一次、内容稳定，前缀缓存才不会被破坏。
8. **`allowed_tools` 只存不消费**：动态工具加载属于 T7b（读完 SKILL.md 后扩工具面），
   本批先把列与路由打通。

## 代价

- 一回合多两次 `skills.list` + 一次物化（都是小读；物化幂等）。
- DB 行与磁盘可能短暂不一致（回合之间 agent 改文件）；本批只做"发现 + 不删除"，
  不做回写 DB 的 reconciler（见 T7b / 后续批次）。
- `files jsonb` 不适合超大技能（> 1 MiB）；真要长到那个量级再换对象存储。
- lock 的 `sourceType` 沿用 dsalpa 的字面值 `langalpha-user`（格式跨实现共享，
  改名会让同一台机器上的两个实现互相把对方内容当自装）。

## 何时重估

- 技能上限（1 MiB / 64 文件）被真实用户频繁顶到；
- 需要双向同步（agent 改技能回写 DB）时，引入 reconciler 并把 `sync.linkedSkillId` 用起来；
- T7b 落地后，`allowed_tools` 的语义要从"存档"变成"运行时工具面"。

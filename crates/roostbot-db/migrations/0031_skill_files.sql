-- 技能（T7a）：多文件、斜杠命令、工具白名单、确认状态。
--
-- 迁移编号说明：0030 已被 T5/T6 两条并行批次占用，本批从 0031 起编号。
--
-- 形状与理由（对照 dsalpa 的 `026_user_skills.py`）：
--   * `files jsonb`：path → text。技能是**一棵目录**（SKILL.md + references/ + scripts/），
--     不是一段正文。为什么是 jsonb 而不是对象存储（archive_blob）：
--     我们的真相在 Postgres、单技能上限 1 MiB，内联一次读写就是一次行读；
--     引入对象存储只会把"行在、字节取不到"变成一种新的失败模式
--     （dsalpha 用 `CHECK ((archive_key IS NULL) <> (archive_blob IS NULL))` 明令禁止它）。
--   * `content` 保留：旧行（插件 fan-out / 批次 8 的单条正文）不迁移，读时
--     `files` 为空就回退到 `content`。写路径两者都填（content = 条目文件正文），
--     这样任何还只看 content 的读路径（旧客户端、旧测试）继续正确。
--   * `entry_path`：入口文件，默认 SKILL.md（多文件技能里模型先读它）。
--   * `content_hash`：整棵树的内容地址（`sha256:<hex>`，按路径排序后哈希），
--     `skills-lock.json` 用它判断"要不要重写这个目录"。
--   * `file_count`：文件数，列表接口不用再解 jsonb 就能报大小。
--   * `command`：斜杠命令别名。创建后**以列为准**（SKILL.md frontmatter 只做种子）。
--   * `allowed_tools`：T7b 的"读了它之后工具面多出/限定为这些"；本批只存不消费。
--   * `confirmed`：外部来源（插件 / 导入）先置 false，等用户确认后才生效。
--     默认 true：用户自己在 API 里亲手建的技能不需要再确认一次。
--
-- 并发不变量：`command` 在作用域内大小写不敏感唯一（两条部分唯一索引，理由同
-- 0013 的 name —— 唯一索引把 NULL 当互不相等，一条索引管不住用户级）。
-- 注意"名字本身就是默认触发词"，所以名与别名之间的冲突由 API 层先查（跨列）。

alter table skills
    add column files         jsonb   not null default '{}'::jsonb,
    add column entry_path    text    not null default 'SKILL.md',
    add column content_hash  text    not null default '',
    add column file_count    integer not null default 0,
    add column command       text,
    add column allowed_tools jsonb   not null default '[]'::jsonb,
    add column confirmed     boolean not null default true;

-- 旧行回填：一条 content = 一个 SKILL.md。哈希留空（'' 的意思是"还没算过"，
-- 同步遇到空哈希会重算并回写，不需要在迁移里把 sha256 塞进 Postgres）。
update skills
   set files = jsonb_build_object(entry_path, content),
       file_count = 1
 where files = '{}'::jsonb and content <> '';

create unique index skills_user_scope_command
    on skills (user_id, lower(command))
    where workspace_id is null and command is not null;
create unique index skills_workspace_scope_command
    on skills (workspace_id, lower(command))
    where workspace_id is not null and command is not null;

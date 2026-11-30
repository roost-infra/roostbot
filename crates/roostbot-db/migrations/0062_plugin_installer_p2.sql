-- 插件安装器 P2（issue #255）：内容指纹 + subagent 组件。
--
-- 0018/0023 已经把插件做成"分发包装"：`skills/<name>/` 与 `mcp.json` 条目
-- fan-out 成两张表。P2 补两件事：
--
-- 1. `plugins.content_hash`：整包内容指纹（plugin.json / mcp.json / README /
--    skills / subagents 的规范化 sha256）。同一版本重复上传、更新是否真的变了、
--    以及将来做增量同步，都以这一列为准；不靠 manifest 里的 `version`——
--    上游经常改内容不升版本。
-- 2. `plugin_subagents`：包里的 `agents/<name>.md`（Claude/Codex/Cursor 方言）
--    fan-out 成一行。它和 `skills` / `mcp_servers` 一样带 `source_plugin`
--    provenance：卸载 / 更新按它删行，agent 侧不需要知道"插件"存在。
--
-- 并发不变量写在数据库里（AGENTS.md 第 4 条）：
--   * 同一用户的 subagent 名唯一（大小写不敏感）：`unique (user_id, lower(name))`；
--   * provenance 索引 `(user_id, source_plugin)` 是卸载 / 更新的定位器。
-- 组件级重名（用户自己建了同名 subagent）由唯一索引拒绝，API 报 `exists`，
-- 与技能 / MCP 的语义一致。

alter table plugins
    add column content_hash text not null default '';

comment on column plugins.content_hash is
    '整包规范化内容指纹（issue #255）；空串是 0062 之前的旧行';

create table plugin_subagents (
    id            uuid primary key,
    user_id       text not null references users (id) on delete cascade,
    -- 稳定标识（`agents/<name>.md` 的 name；落库前归一成 [a-z0-9_-]）。
    name          text not null check (char_length(name) between 1 and 64),
    -- 给人看的名字；包里的 `display_name` / frontmatter `name`，缺省同 name。
    display_name  text not null default '',
    description   text not null default '',
    -- 正文（frontmatter 之后的部分）；大小上限在 API 层判定。
    instructions  text not null,
    enabled       boolean not null default true,
    source_plugin text not null,
    created_at    timestamptz not null default now(),
    updated_at    timestamptz not null default now()
);

-- 用户级唯一：大小写不敏感，与 skills 的部分唯一索引同一套做法。
create unique index plugin_subagents_user_name
    on plugin_subagents (user_id, lower(name));
-- 卸载 / 更新 / 启停的定位器（source_plugin 永远非空：这张表只服务插件）。
create index plugin_subagents_by_source
    on plugin_subagents (user_id, source_plugin);

-- 降级（手工执行；回滚二进制前先删台账行，见 0057 的说明）：
--   drop table if exists plugin_subagents;
--   alter table plugins drop column if exists content_hash;
--   delete from _sqlx_migrations where version = 62;

-- 批次 12c：插件从"空壳工具"改成 **分发包装**（dsalpha 的 model）。
--
-- 核心约定（`docs/contracts/plugins.md`）：插件不是第四层配置，而是一次 fan-out：
-- `skills/` 的每个目录写成一行 `skills`，`mcp.json` 的每个条目写成一行
-- `mcp_servers`，两处都盖 `source_plugin` 戳。解析器（`.agents/skills` 投影、
-- 工具面）**永远不需要知道插件存在**——它只读这两张表。
--
-- 因此这里只加"来源"与"启停"两列：
--   1. `source_plugin`：谁 fan-out 出来的。NULL = 用户自己建的（不受插件卸载/启停影响）；
--   2. `skills.enabled`：插件停用时不删行，只置 false（`.agents/skills` 投影过滤它）。
--      `mcp_servers.enabled` 在 0007 就有，复用。
--
-- 索引按 `(user_id, source_plugin)` / `(workspace_id, source_plugin)` 而不是只按
-- `source_plugin`：卸载 / 启停都是"这个用户的这个插件"，扫描面最小。
-- 部分索引（where ... is not null）让用户自己建的行不进索引——它们永远是大多数。

alter table skills add column source_plugin text;
alter table skills add column enabled boolean not null default true;

create index skills_by_source_plugin
    on skills (user_id, source_plugin) where source_plugin is not null;

alter table mcp_servers add column source_plugin text;

create index mcp_servers_by_source_plugin
    on mcp_servers (workspace_id, source_plugin) where source_plugin is not null;

-- 插件行本身不再存工具清单（v1 没有插件工具），改为记录安装事实：
--   * `manifest`：plugin.json 原文（未知字段保留，export 原样回写）；
--   * `mcp_document`：mcp.json 原文（export 原样回写；NULL = 包里有这个文件但为空）；
--   * `readme`：README 原文（capped），export 原样回写；
--   * `components`：安装报告里的每组件结果（含 invalid/skipped 这种没有落行的）；
--   * `source_ref`：上传文件名（v1 只有 upload 一种安装来源）。
alter table plugins add column mcp_document jsonb;
alter table plugins add column readme text;
alter table plugins add column components jsonb not null default '[]'::jsonb;
alter table plugins add column source_ref text;

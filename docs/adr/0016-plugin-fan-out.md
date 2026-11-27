# ADR 0016：插件是分发包装，不是第四层配置

- 状态：**已采纳（批次 12c）**
- 日期：2026-11-27

## 背景

批次 12b 把插件做成了"工具宿主"：`plugin.json` 里声明 `tools`，安装后以
`plugin__<name>__<tool>` 注册进 `ToolSurface`，调用一律 `ToolError::Refused`
（v1 没有执行管线）。结果是**空壳**：名字空间、审批标记、启停都能演示，
但插件真正想分发的东西（技能、MCP server）反而装不进去。

dsalpha 的定位相反（`src/server/services/plugins/__init__.py:1-8`）：

> The plugin is a **wrapper, never a fourth config tier**: components fan into
> `user_mcp_servers` / `user_skills` stamped with provenance, and the resolver
> **never learns plugins exist**.

## 决策

1. **插件只做 fan-out**：`skills/<name>/` → `skills` 表一行（用户级），
   `mcpServers.<key>` → `mcp_servers` 表一行（当前用户的 home 工作区）。
2. **provenance 写在列上**：`skills.source_plugin` / `mcp_servers.source_plugin`
   （迁移 `0023_plugin_provenance.sql` + 部分索引）。卸载按它删行，启停按它翻
   `enabled`。
3. **agent 侧零感知**：`.agents/skills` 投影与工具面只读技能 / MCP 两张表；
   `plugin__` 前缀、`PluginTool`、`plugin_tools.rs` 全部删除。
4. **插件行只记录安装事实**：`plugin.json` / `mcp.json` / README / 每组件结果，
   export 从当前行重新打包，能 round-trip。
5. **安装不是事务**（与 dsalpha 一致）：先占插件名（同名 409），再 fan-out，
   最后写组件报告；中途失败回滚已写行。

## 代价

- 需要解包依赖（`zip` / `flate2` + `tar`）与 multipart 上传；包格式成为对外契约。
- 技能只有一个 `content` 字段：多文件技能按约定拼成一份文本（v1 取舍）。
- 同名组件跨插件冲突只能报 `exists`（用户先卸载占名的插件）。

## 何时重估

- 需要"插件级工具"或插件自带执行器时（届时应新增一个组件类型，而不是复活
  `plugin__` 命名空间）。
- 技能改成多文件归档（`skills` 表加 blob / 对象存储）时。

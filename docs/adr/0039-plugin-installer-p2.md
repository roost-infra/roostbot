# ADR 0039：插件安装器 P2——先校验后写、方言发现、握手与 subagent

- 状态：**已采纳（issue #255）**
- 日期：2026-11-30
- 关联：[`0016-plugin-fan-out`](0016-plugin-fan-out.md)

## 结论

在 0016 的"插件是分发包装"之上补安装器 P2：

1. **先校验后写库**。解包 / 方言根发现 / `plugin.json` / closed-schema `mcp.json` /
   `extensions` / `secrets` / `files` 白名单全部是纯函数；安装前的数量上限、
   凭据可解析、MCP 握手也在任何行落库之前完成。失败要么 422，要么 4xx，
   **一个组件都不写**。
2. **方言与 bare skills**。清单候选 `plugin.json` / `.claude-plugin/plugin.json` /
   `.codex-plugin/plugin.json` / `.cursor-plugin/plugin.json`；mcp 文件候选
   `mcp.json` / `.mcp.json`。没有清单但有 `SKILL.md` 时合成一个
   `version=0.0.0` 的 bare-skills 插件（名字从文件名 / `subdir` 派生）。
3. **组件三类**：`skill` / `mcp` / `subagent`（`agents/*.md`）。subagent 落到
   `plugin_subagents`（迁移 0061），与另外两类一样带 `source_plugin`，
   卸载 / 启停 / 更新按 provenance 处理。
4. **`plugins.content_hash`**：整包规范化 sha256，更新时覆写；同版本改内容也能
   被看见。`content_hash` 不是并发令牌，只是一个内容指纹。
5. **握手策略**：包内绝对路径 stdio 命令真正跑一次 `initialize`；裸命令
   （`npx` / `uvx`）只查 PATH，不在安装时下载/执行；HTTP 只对回环地址探活
   （避免安装请求变成 SSRF 跳板与公网抖动源）。失败 → 422 `mcp_handshake_failed`。
6. **凭据**：`plugin.json.secrets[]` 声明必须能在 vault 或本次上传的 `secrets`
   里解析，否则 422 `plugin_secrets_required`；用户提供的值写入用户级 vault
   （AES-GCM），明文只在请求内存里存在。`env` / `headers` 的显式
   `{"secret": "NAME"}` 绑定被接受；内联明文仍只提示、不落库。

## 代价

- 安装仍是**补偿式事务**（先校验 → 写插件行 → fan-out → 失败回滚），不是跨
  三个 store 的数据库事务：`skills` / `mcp_servers` / `plugin_subagents` 各有
  独立 store。极端情况下（进程在 fan-out 中途崩溃）可能留下带 provenance 的
  行，重装 / 卸载会清理。
- 更新仍是"先删旧 fan-out 再装新的"，不是逐组件 detach；用户对插件组件的
  本地改动会在更新时被新包内容替换（与 0016 一致）。
- 裸命令的握手推迟到首次运行；安装期只能证明"命令在 PATH 上"。
- subagent 只落定义（名字 / 描述 / 正文 / 启停），不接角色工具面。

## 何时重估

- 需要"跨 store 真事务"时：把 `PluginStore` 的写入收进一个 pg transaction，
  内存实现用快照回滚。
- 需要保留用户对组件的本地改动（`detached` / `edited`）时：给
  `skills` / `mcp_servers` / `plugin_subagents` 加"安装时 hash"，更新时对比。
- 远端 URL / git 安装与 Discover 市场落地时（当前明确 501）。

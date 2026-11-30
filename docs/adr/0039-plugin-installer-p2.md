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
   `plugin_subagents`（迁移 0062），与另外两类一样带 `source_plugin`，
   卸载 / 启停 / 更新按 provenance 处理。
4. **`plugins.content_hash`**：整包规范化 sha256，更新时覆写；同版本改内容也能
   被看见。`content_hash` 不是并发令牌，只是一个内容指纹。
5. **握手策略**：安装期**只做静态校验，不启动**上传包指定的宿主程序。stdio
   组件（绝对路径与 `npx` / `uvx` 这类裸命令）都不跑 `initialize`、不下载
   依赖、不查 PATH；握手完全推迟到首次运行——安装请求不替包内代码提供执行
   入口。HTTP 只对回环地址探活，且探活**不跟随重定向**（避免安装请求变成
   SSRF 跳板与公网抖动源；公网 URL 的可用性交给首次运行）。探测结果以
   `report.probes` 逐组件标 `passed` / `skipped`；真正失败 → 422
   `mcp_handshake_failed`，`detail` 带 `component` / `reason`。
6. **凭据**：`plugin.json.secrets[]` 声明必须能在 vault 或本次上传的 `secrets`
   里解析，否则 422 `plugin_secrets_required`；用户提供的值写入用户级 vault
   （AES-GCM），明文只在请求内存里存在。`env` / `headers` 的显式
   `{"secret": "NAME"}` 绑定只支持**同名**——运行时 ref 名就是 vault 名，
   `{"secret": "KEY"}` 的 KEY 必须等于 env 变量名 / header 名；跨名绑定在条目级
   明确拒绝（该条 `invalid`，reason 指向「ref 名就是 vault 名」），不做"看起来
   装上了、运行时却不带凭据"的静默错绑。内联明文仍只提示、不落库。
7. **URL 安装（#255）**：`POST /api/v1/plugins` 的 `{source_url}` 走
   `plugin_source` 下载闸门——仅 http/https、拒绝内网 / 回环 / 保留地址、DNS
   钉住、禁重定向、不读代理环境变量（`no_proxy`）、10 s 总超时、≤ 8 MiB；
   下载后复用上传的校验 + 安装管线（201 + `Content-Location`，同名仍 409）。
   `plugins.source_ref` 只存 `scheme://host[:port]/path`，丢掉 query / fragment
   （不把预签名凭据落库）。远程更新 `POST …/{name}/update` 仍 501。

## 代价

- 安装仍是**补偿式事务**（先校验 → 写插件行 → fan-out → 失败自动回滚），不是
  跨三个 store 的数据库事务：`skills` / `mcp_servers` / `plugin_subagents` 各有
  独立 store。进程在 fan-out 中途崩溃时 rollback 没机会跑，会留下插件行 +
  部分带 provenance 的行。**重装不是恢复手段**：同名安装先报 409
  `plugin_exists`，且不会清理已写组件。恢复方式是先
  `DELETE /api/v1/plugins/{name}`（按 `source_plugin` 删三类组件行，再删插件行），
  再重新安装。卸载本身失败（插件行已不存在 / 存储持续不可用）时没有后台对账
  任务可等，只能人工按 `(user_id, source_plugin / name)` 清理：

  ```sql
  delete from skills where user_id = $1 and source_plugin = $2;
  delete from mcp_servers where workspace_id = $3 and source_plugin = $2 and source = 'user';
  delete from plugin_subagents where user_id = $1 and source_plugin = $2;
  delete from plugins where user_id = $1 and name = $2;
  ```

  定位器出处：`delete_by_source_plugin`（`crates/roostbot-db/src/repo/skills.rs`）、
  `delete_servers_by_source_plugin`（`crates/roostbot-store/src/mcp/pg.rs`）、
  `PluginSubagentRepo::delete_by_source` 与 `PluginRepo::delete`
  （`crates/roostbot-db/src/repo/plugins.rs`）。
- **对 #255 的明确偏离（事务）**：#255 的「事务落库」要求写的是"失败回滚，
  不留半个插件"；v1 选择上面的补偿式回滚，**不是**跨 store 单事务。原因：三个
  store（`skills` / `mcp_servers` / `plugin_subagents`）各有独立 trait，共享
  同一个 PG 事务需要把仓储存取层改成接收事务执行器（store trait + pg/memory
  实现 + repo 全量改签名），超出 P2 安装器的局部改动。剩余风险：进程在
  fan-out 中途崩溃会留下插件行 + 部分 provenance 行，启动期没有对账任务
  （恢复见上）。重估时机：要求 #255 的事务保证时，先做仓储存取层事务化；只把
  `PluginStore` 包进一个 pg transaction 不够（组件写在三个 store，见
  「何时重估」第一条）。
- 更新仍是"先删旧 fan-out 再装新的"，不是逐组件 detach；用户对插件组件的
  本地改动会在更新时被新包内容替换（与 0016 一致）。
- **对 #255 的明确偏离（detach）**：#255 的「组件 detach 保留」要求 v1 没有
  实现——没有 detach API，更新按 `source_plugin` 删旧组件再装新包，用户对
  组件的本地改动会被新包覆盖（见上）。原因：detach 需要额外标记 / 列 + 更新时
  按"是否本地改过"逐组件决策，v1 只有 provenance。重估时机：P2 之后要做组件
  本地改动保留时（见「何时重估」的安装时 hash 方案）。
- stdio 组件的握手完全推迟到首次运行；安装期不证明命令存在或可执行
  （宁可首次运行时失败，也不让安装请求执行上传包指定的程序）。
- subagent 只落定义（名字 / 描述 / 正文 / 启停），不接角色工具面。

## 何时重估

- 需要"跨 store 真事务"时：先做**仓储存取层事务化**——store trait 接收事务
  执行器，pg 实现复用同一个 transaction，内存实现用快照回滚；覆盖 plugins /
  skills / mcp_servers / plugin_subagents 四处写入（只包 `PluginStore` 不够）。
- 需要保留用户对组件的本地改动（`detached` / `edited`）时：给
  `skills` / `mcp_servers` / `plugin_subagents` 加"安装时 hash"，更新时对比。
- 支持**跨名**凭据绑定时：`mcp_servers` 需要新增绑定列（env / header 名 →
  vault 名）并在运行时按列解引用，而不是只按 ref 名解引用；v1 因此明确拒绝
  跨名绑定（见结论 6）。
- git 来源与 Discover 市场落地时（URL 安装已实现；远程 update 仍 501）。

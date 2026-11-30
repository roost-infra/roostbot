# ADR 0041：MCP 放置（host | sandbox）与工具发现缓存

- 状态：**已定（Accepted）**
- 日期：2026-11-30
- 关联：#256、#253、#254、#286、[ADR 0032](0032-workspace-tool-surface.md)、
  `docs/contracts/mcp.md` §4、`docs/design/mcp-connectors.md` §5

## 背景

MCP 的「工具在哪发现、在哪调用」过去由 transport 隐式决定：stdio 一定在沙箱，
http/sse 既能被控制面 typed call（T4 的 direct 工具面），也能被沙箱 wrapper 直连。
#286 的 app connector 是 **HTTP MCP，但调用必须发生在沙箱**（Composio 的 hosted
MCP 端点），控制面 probe 只用于发现/缓存。如果继续按 transport 推断放置，
#286 做完后调用位置仍会与设计不一致。

同一件事的另一半是发现：`POST .../discover` 过去一律 503，工具快照只能由测试或
OAuth 刷新写入；也没有"同配置不重复握手"的缓存键，无法回答"这个清单是什么时候、
按哪份配置拿到的"。

## 结论

1. **放置是一等配置**：`mcp_servers.placement ∈ {host, sandbox}`。
   - `stdio` 只能是 `sandbox`（库 check + API 校验；控制面不能 spawn 用户进程）。
   - `http/sse` 默认 `host`（保持 P1/T4 的 direct 行为）；显式写 `sandbox` 时，
     控制面不再为它装配 direct 工具（`placement_sandbox`，409）——host 侧 probe
     只用于发现/缓存，不代表调用可以留在 host。
   - connector 类行默认 `sandbox`：默认规则收敛在
     `mcp_surface::default_placement(transport, connector)`，#286 注册 Composio 行
     时复用，不再各自猜一次。
   - `placement` 变化推进 `mcp_servers.version` 与 `workspaces.mcp_config_version`
     （0060 触发器的比较列集合扩两列）。
2. **发现缓存键 = 配置指纹**：`mcp_discovery_snapshots.fingerprint` 是
   sha256(transport, command, args, env_refs, url, header_refs,
   `discovery_uses_secrets`)。**不含** `enabled`、`placement` 与 prompt-only 列
   （description / instruction / tool_exposure_mode）：开关与调用位置不改变
   `tools/list` 的结果。
   - 命中（指纹相同且 < 10 分钟）直接返回缓存，不重复握手；配置变了指纹就不命中。
   - 工具行仍只落 `mcp_tool_snapshots`（绑定唯一来源不变）；缓存行只存
     status / error_kind / observed `serverInfo` / tool_count / 时间。
3. **失败也缓存**：发现失败写 `status=error + error_kind`
   （missing_dependency / credentials / network / protocol / timeout / other），并在
   同一个事务里清掉旧工具行。**不暴露半套工具**：`GET .../tools` 只会看到空清单
   + `synced_at=null`，不会被上一份配置的工具污染。
4. **发现执行位置按 transport**：http/sse 在控制面 probe（`initialize` →
   `tools/list`，支持 `nextCursor` 分页；只有 `discovery_uses_secrets=true` 才带
   vault header）；stdio 在沙箱里经 `ExecServer` 起一次性 sidecar。local / docker /
   daytona 走同一条 `SidecarSandbox` 代码路径，所以工具清单不会因 provider 分叉。
5. **暴露形态真正生效**：server 行 `tool_exposure_mode` 在 direct / overlay /
   preset 装配时统一走 `mcp_surface::exposure_description`（summary = 首句 +
   160 字符；detailed = 原文，≤ 4000 字符）。`annotations.readOnlyHint` 落
   `mcp_tool_snapshots.read_only`，在工具描述与 prompt 能力段标「只读」。
   server 的 `description`/`instruction` 作为**不可信数据**（单行化 + 限长）拼进
   运行时上下文，不改写 prompt 段注册表。

## 代价

- 每条 server 行多两列 + 一张缓存表；`mcp_servers` 的配置触发器重新定义一次。
- 添加/修改 http server 时，`placement` 缺省是 `host`；想让调用只发生在沙箱必须
  显式写 `sandbox`（plain http 的 ptc wrapper 仍可按 binding 生成，这是既有行为，
  本轮没有为它新增 relay）。
- 发现失败现在留下一条 `status=error` 缓存行（10 分钟内不重试），排查上游恢复
  需要等 TTL 或改配置；这是"不对坏 server 连续握手"的代价。
- stdio 发现会在沙箱里起一次一次性 daemon（用完即停）；冷启动（uvx/npx 首次）
  可能到 60 秒，discover 是显式用户动作，不阻塞回合。
- 用户级 server 没有独立的 `discover` 路由：OAuth 行仍走
  `oauth/refresh-schemas`，#286 注册 connector 行时再补（与 #286 的依赖一致）。

## 何时重估

- egress relay / T5 会话落地后：host 放置的 http 调用应改走 relay，
  `placement=sandbox` 的 connector 行应不再依赖沙箱直连 vendor。
- 需要"发现失败自动重试"或按 server 自报 `serverInfo.version` 主动失效时：
  当前只按配置指纹 + TTL 失效，server 自己在不重启的情况下换工具清单不会被发现。
- 若工具量普遍超过 200 个或 schema 超过 400k 字符：上限会按列表位置截断，
  应改成显式的"超出即整台 server 失败"或按工具类别过滤。

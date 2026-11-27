# MCP 落地任务清单（T1–T5）

> 依据 `docs/design/mcp-connectors.md` 的差距分析。**每一层都必须先读懂 dsalpha 的实现再动手**，
> 否则会出现"接口全绿、沙箱里没有东西可调"。

## 依赖图

```
T1 快照+绑定+名称折叠 ─┬─→ T3 沙箱 overlay 生成 ─→ T5 egress relay
                        └─→ T4 直接工具面
T2 沙箱 MCP 客户端 ─────┴─→ T3
```

## T1：工具快照 + 绑定 + 名称折叠

**读**：`services/tool_binding.py`、`mcp_tool_split.py`、`services/egress.py`（`fold_tool_name`）、
`app/mcp_catalog.py:192`（tools 端点）。

**做**：
- 迁移 `0029_mcp_snapshots.sql`：`mcp_tool_snapshots(server_id, tool_name, schema jsonb, binding text, synced_at)`，
  `binding ∈ ('ptc','direct','both')`，默认 `ptc`；
- 绑定决策函数（一条实现，多处调用）：`用户 override > 行预设 > 组默认 > ptc`，再按允许集合钳；
- `GET /mcp/servers/{name}/tools` 返回每个工具的 `binding` 与 `source`（`user|preset|group|default|policy`）；
- 名称折叠：`fold_tool_name`（lower + 去分隔符）在**快照、绑定、relay、wrapper** 四处共用；
- 下单类工具**永远 direct** 的规则位（v1 无券商，但函数要有且有测试）。

**验收**：绑定优先级有 6 条测试；折叠后大小写/分隔符变体判为同一工具；无快照的 server 不出现在两条路径。

## T2：沙箱 MCP 客户端

**读**：`ptc_agent/core/sandbox/mcp_client_runtime.py`（2000+ 行，重点 `_normalize/_require_enabled/_resolve_vault_refs`）。

**做**：
- 单文件 Python 客户端，放进仓库 `assets/mcp/mcp_client.py`，由 overlay 写入沙箱；
- 支持 `stdio`（起进程、JSON-RPC over stdio）与 `http`（streamable）；
- 每次调用前 `_require_enabled`（按 `<ws>/.agents/tools/mcp_client_config.json`）；
- 结果体积上限（单次 256 KiB，超出落临时文件只回路径）；
- 工具名折叠与 T1 一致。

**验收**：在 **local provider 的真沙箱目录**里跑一个 `demo` stdio server（我们自己的 Python 脚本），
`from tools.demo import echo` → 返回 `echo` 的输入；未启用的 server 抛明确错误。

## T3：工作区 overlay 生成

**读**：`ptc_agent/core/sandbox/tool_overlay.py`（两级 + flock + 版本戳）。

### 目录形态（已裁定，与 dsalpha 一致）

```text
<ws>/.agents/tools/            ← 这个目录**本身就是** Python 包 `tools`
  __init__.py
  mcp_client.py                ← T2 的客户端（同目录，wrapper 里 `from mcp_client import call_tool`）
  mcp_client_config.json       ← 本工作区启用的 server 集合
  <server>.py                  ← 每个 server 一个 wrapper 模块
  <server>/docs/…              ← 可选文档树
```

- `sys.path` 加的是 **`<ws>/.agents`**（不是 `.agents/tools`），因此 `import tools.<server>`；
- 客户端通过 `tools.__path__[0]` 定位 config（dsalpha 同款），并保留"向上找 `.agents/tools/`"的兜底；
- 机器级并集放 `<ws>/.agents/.internal/tools/`（agent 够不到，不进 sys.path）。

**做**：
- 每个工作区生成上面这一层；
- 机器级 `_internal/tools/` 并集（local 用目录、docker 用 `ExecServer::write`）；
- 变更走**沙箱内 flock 的脚本**，版本戳在锁内；
- 禁用 server → 无链接、无文档、无配置条目；
- 与 PTC 的 `sitecustomize` 对接：`tools` 包在 `sys.path` 上。

**验收**：两个工作区共享一台机器、各自启用不同 server，各自只能 import 自己的；
禁用后重新 import 失败。

## T4：直接工具面

**读**：`mcp_tool_split.py` 的 `DirectTool`、`tool_binding.py` 的审批轴。

**做**：
- `direct` / `both` 的工具 schema 注入 `ToolSurface`（名字带 server 前缀，折叠后判重）；
- 调用路径：控制面直接调沙箱 MCP 客户端（或 relay），**不经模型生成代码**；
- 审批：按 bot 的 `approval` 档；`direct` 工具默认走 `ask`。

**验收**：`binding=direct` 的工具出现在工具面、可调用、产生审批 item；`binding=ptc` 的不出现。

## T5：egress relay

**读**：`mcp_client_runtime.py:492-544`（`_load_relay_credentials`/`_resolve_relay`）、`services/egress/`。

**做**：
- `POST /v1/egress/{grant_id}`：per-run token（绑 run_id + server），header 白名单，55s 墙；
- **拒绝**把 `direct`-only 的工具给沙箱调用者（403 `tool_not_sandboxable`）；
- 沙箱侧凭据文件由宿主每次会话重写（不许长期有效）。

**验收**：token 过期 401；`direct` 工具经 relay 调用被拒；正常调用透传 vendor 响应。

## 通用纪律

1. 每个任务先写一段"我读到了什么"到汇报里，再给实现；
2. 门禁 `fmt / clippy -D warnings / cargo test --workspace` 全绿（Python 侧 `python -m py_compile` + 自带测试）；
3. 不跑 `cargo clean`，不并发跑 pg-smoke；
4. 禁止在接口层"返回 200 但沙箱里没东西"——每个验收都有可执行的端到端步骤。

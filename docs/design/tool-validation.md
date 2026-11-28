# 工具参数校验：schema 生成 vs 运行时校验

> 关联：issue #54、[`docs/reference/pi-agent-lessons.md` §7](../reference/pi-agent-lessons.md)。
> 状态：已实现（MCP 全量 + 行情工具两件）。

## 0. 结论先行

```
① schemars / MCP inputSchema 只负责"把约束写给模型看"，不负责执行
② 执行者是 roostbot-tools 的 tool_args：按 schema 校验，返回第一个违约
③ MCP 工具在调用上游之前校验：坏参数本地拒，省一次往返，错误可分
④ 内置工具只在"带真实约束"的高频工具上接入，不一次性全量开
⑤ 错误带 JSON Pointer（instance_path）与稳定 code invalid_tool_arguments
⑥ 编译缓存按 schema 内容做键：同一份 schema 只编译一次，schema 变了自动失效
```

## 1. 问题

`schemars`（内置工具）与 MCP server 的 `inputSchema` 都只**生成** JSON Schema：
schema 会原样交给模型，但运行时只有两条校验路径——

1. 内置工具：`serde_json::from_value`。serde 只看**类型**，`minimum`、`pattern`、
   `maxLength`、`required`、`additionalProperties` 全部不生效；
2. MCP 工具：只检查"参数是不是 JSON 对象"。必填缺失、类型错、多余字段都要等
   远端 server 回——多一次往返，而且"参数错"与"server 坏了"在指标和日志里混在
   一起。

结果是 **schema 与行为之间没有绑定关系**：模型看得到约束，代码不检查。

## 2. 分工（本仓的边界）

| 层 | 由谁负责 | 本仓现状 |
|---|---|---|
| **生成** | `schemars`（Rust 类型 → schema）/ MCP server（`tools/list`） | 已有，不动 |
| **提供** | `ToolSpec::parameters`（内置）/ `inputSchema`（MCP） | 已有，不动 |
| **校验** | `roostbot_tools::tool_args::validate_args` | **本次新增** |
| **类型收窄** | serde 反序列化（工具自己的 `Args` 结构） | 已有，保留 |
| **业务规则** | 工具实现里的显式检查（日期是否存在、区间倒置…） | 保留 |

一句话：**schema 是合同，serde 是类型守门员，`tool_args` 是合同执行者。**
三者不互相替代：

- `tool_args` 拒绝 `days: 0`（schema 的 `minimum`），serde 拒绝 `days: "abc"`
  （类型），业务代码拒绝 `start_date > end_date`（语义）。
- serde 仍然保留：schema 校验通过不等于 Rust 类型一定可反序列化
  （例如 `oneOf` 分支、未知枚举值），serde 是最后一道类型收窄。

## 3. 模块位置与为什么

实现放在 **`crates/roostbot-tools/src/tool_args.rs`**，而不是 `roostbot-agent`：

- `roostbot-agent` 是**循环/协议** crate，被 compaction、providers 等多个 crate
  依赖；把 `jsonschema`（会带 regex/url 相关依赖）放进 agent 会让所有依赖方都
  背上它；
- 需要校验的两端——内置工具（`roostbot-tools`）与 MCP 工具（`roostbot-api`）——
  都依赖 `roostbot-tools`，放这里依赖方向最干净；
- `ToolArgumentError → ToolError` 的转换也在这里（`ToolError` 在 agent，但
  转换的 impl 可以放在本地类型一侧）。

`roostbot-api` 里再加一个薄封装 [`mcp_args::validate_mcp_arguments`]
（`crates/roostbot-api/src/mcp_args.rs`），统一 MCP 的降级策略。

## 4. 接入点

### 4.1 MCP 工具（优先）

两条 MCP 路径都在**调用上游之前**校验：

| 路径 | 文件 | schema 来源 |
|---|---|---|
| 工作区 MCP server（direct 绑定） | `crates/roostbot-api/src/mcp_direct.rs` | 快照里的 `inputSchema` |
| 预设 MCP（`assets/mcp/*.json`） | `crates/roostbot-api/src/mcp_presets.rs` | `tools/list` 的 `inputSchema` |

```rust
// mcp_direct.rs / mcp_presets.rs 的 call()
crate::mcp_args::validate_mcp_arguments(&self.spec.name, &self.spec.parameters, &args)?;
// ↑ 失败直接返回，requests 不会发出去
```

**降级策略**：schema 自身编译失败（server 给了坏 schema）时记录 warn，退回"只检查
JSON 对象"，不阻断本来可用的工具。这是 fail-open 的一侧，与旧行为一致；参数违约
则一定 fail-closed。

### 4.2 内置工具（先接带约束的高频工具）

本次接入两个行情工具（`crates/roostbot-tools/src/market.rs`）：

| 工具 | 约束（真实生效） |
|---|---|
| `get_quote` | `symbols` 的 `maxItems: 20` |
| `get_daily_prices` | `symbol` 的 `minLength/maxLength` 与 `pattern`；`days` 的 `minimum: 1` / `maximum: 500`；`start_date` / `end_date` 的 `YYYY-MM-DD` `pattern` |

```rust
// 先 schema，后 serde
let spec = <Self as Tool>::spec(self);
crate::tool_args::validate_args(&spec.parameters, &args).map_err(ToolError::from)?;
let parsed: GetDailyPricesArgs = serde_json::from_value(args)...
```

**为什么不全量开**：严格校验会改变既有工具的失败语义（以前静默 clamp / 到上游才
报错），需要为每个工具补"非法参数"的契约测试；本次先把 MCP 这一层（schema 现成、
收益最高）与两个高频工具接上，其余工具保持现状，后续按工具逐个接。

**一个真实的行为变化**：`get_daily_prices.days` 以前越界会被 `clamp(1, 500)`，
现在 `days: 0` / `days: 99999` 在本地被 schema 拒绝（`/days` + `minimum` /
`maximum`），不再静默改写。`500` 边界仍然是合法调用。业务代码保留 clamp 作为
schema 缺失时的兜底。

## 5. 编译缓存

`SchemaCache`（`tool_args.rs`）：

- 键 = **schema 的规范化 JSON 文本**，不是工具名。原因：MCP server 可以重新同步
  `tools/list`，同名工具的 schema 会变；按名字缓存会把旧 validator 留给新 schema。
  对稳定工具而言，效果等价于"每个工具一个编译结果"。
- 值 = `Arc<jsonschema::Validator>`；校验在锁外跑，只有查找/插入在 `Mutex` 内。
- 编译失败也会缓存（记 `Err`），避免每次调用都重试坏 schema。
- 进程级 `global_cache()` 供所有工具共用；`SchemaCache::new()` 给测试隔离。
- 计数器 `SchemaCache::compilations()` 用于断言"两次调用只编译一次"。

## 6. 错误形状

稳定 code：**`invalid_tool_arguments`**，HTTP 语义 **400**。`detail` 是对象：

```json
{
  "code": "invalid_tool_arguments",
  "message": "工具参数不合法",
  "instance_path": "/days",
  "keyword": "maximum",
  "reason": "99999 is greater than the maximum of 500"
}
```

- `instance_path` 是 JSON Pointer（根级违约是空串 `""`）；
- **不包含** `schema_path` / 完整 schema / 内部结构；
- `reason` 是 `jsonschema` 的说明，截断到 300 字符，避免大数组把工具结果撑爆。

进工具协议时（`impl From<ToolArgumentError> for ToolError`）：

- 参数违约 → `ToolError::Coded { code: "invalid_tool_arguments", message }`，
  `message` 含 JSON Pointer，模型能据此自我修正；
- schema 坏 → `ToolError::Failed`（服务端问题，不是 400），对外只给一句
  "工具参数 schema 不合法"，细节只进日志。

> 说明：当前引擎把工具错误作为 `tool_result` 回给模型，没有独立的
> "直接调工具" HTTP 端点。`ToolArgumentError::status()` / `detail_json()` 是给
> 未来直接调用面（以及第 6 节的契约测试）用的稳定形状；现在 HTTP 面若转发
> `ToolError::Coded`，按 400 处理即可。

## 7. 测试

- `tool_args` 单测：`minimum` / `pattern` / `maxLength` / `required` /
  `additionalProperties` / 嵌套数组路径 / 合法通过 / detail 形状 /
  编译只发生一次 / schema 变化重编译 / 坏 schema 只编译一次且不泄露细节；
- MCP：假 server 断言坏参数被本地拒（`tools/call` 一次都没收到）、合法参数照常
  发；覆盖预设 MCP 与工作区 direct MCP 两条路径；
- 内置工具：`get_quote` 21 个 symbol、`get_daily_prices` 的坏 symbol / 越界 days /
  坏日期格式 / 缺 `symbol` 均在本地拒，且上游调用数为 0；合法边界值（`days: 500`、
  合法日期区间）通过；
- 回归：现有工具测试全绿。

## 8. 不做什么

- **不做类型转换（coerce）**：pi 的 `parse()` = coerce + validate，能救回
  `{"days": "30"}`。这会掩盖模型错误，且需要 telemetry 观察；本次只做严格校验，
  转换留到后续（可参考 pi 的 `{coerce: true}` 显式 opt-in）。
- **不校验工具返回值**：schema 描述的是入参。
- **不在引擎出口全量强制**：`execute_tool` 对所有工具统一校验会一次性改变所有
  工具的失败语义；先按接入点逐个开（MCP 全量、内置工具按需）。
- **不把 `jsonschema` 放进 agent**：见 §3。
- **不改 `deny.toml` 白名单**：新依赖的 license/advisory 由 `cargo deny` 验证；
  若未来 `jsonschema` 引入不在白名单的 license，再单独评估，不为它放宽全局白名单。

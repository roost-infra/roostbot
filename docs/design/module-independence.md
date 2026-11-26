# 模块独立性：哪些可以并行做

> 判断依据：路由的**作用域前缀**（workspace / thread / bot / artifact / user / global）、
> 我们已建的表与外键、以及 dsalpha 各模块的实际语义。
> 结论用于排批次与并行派活，不是架构终局。

---

## 1. 依赖锚点：只有五张表

```
users ──┐
        ├─→ workspaces ──┬─→ threads ──→ items / runs / approvals
        │                 ├─→ artifacts ──→ versions / comments
        │                 └─→ mcp_servers / skills / memory
        └─→ bots ──→ rooms / dm
```

**五个锚点**：`users`、`workspaces`、`threads`、`artifacts`、`bots`。
其它模块要么不落表（行情代理、新闻抓取），要么只挂在这五个下面。

---

## 2. 六个几乎互不依赖的簇

| 簇 | 模块 | 依赖（除锚点外） | 能并行？ |
|---|---|---|---|
| **A. 身份** | users / auth / keys / providers / models / features | 无（只挂 users） | ✅ 已基本完成 |
| **B. 工作区扩展** | skills / memory / memo / knowledge | 只要 `workspaces` + `FileSystem` | ✅ |
| **C. 制品扩展** | public / share-links / content-desk | 只要 `artifacts` | ✅ |
| **D. MCP 配置** | mcp（配置面）+ connected-apps | 只要 `workspaces`（执行面另需沙箱） | ✅（配置面） |
| **E. 多智能体** | bots / rooms / dm | 只要 `bots`；dm 的消息走 threads | ✅ |
| **F. 行情** | market-data / market / news | **无内部依赖**，只需外部数据源 | ✅ |

这六簇之间**没有直接调用**：B 不读 artifacts，C 不读 skills，E 不读制品，F 不读一切。
它们唯一的耦合是"都在同一个 HTTP 进程里"（见 §4）。

---

## 3. 强依赖、不能单独做的

| 模块 | 为什么做不了 | 前置 |
|---|---|---|
| automations（13） | 定时任务要触发线程或 bot 动作，还要调度器 | threads + bots + worker |
| claude-code（13） | 要工作区 + 沙箱里跑 CLI | workspaces + 容器（ADR 0011） |
| computers / sandbox / sec-proxy（29） | 整个"每用户一台机器"的模型 | 容器 |
| wechat / plugins / oauth / marketplace / page-plugins / calendar（25） | 外部集成 + 工作区 | workspaces + 三方凭据 |
| billing（1） | 归属 roost-console | console |
| orders / portfolio / trading-permission（8） | 券商连接 | 待确认（已划出范围） |
| insights / research（4） | 依赖行情数据与制品 | F + C |

---

## 4. 真正的问题：代码层面的"枢纽文件"

模块在**语义**上独立，但现在的代码结构让它们互相冲突：

| 文件 | 谁都要改 | 后果 |
|---|---|---|
| `crates/roostbot-api/src/contract.rs` | 每批都加路由 | 每次合并手工解冲突 |
| `crates/roostbot-api/src/state.rs` | 每批都加 store 字段 | 同上，且构造链复杂 |
| `crates/roostbot-api/src/error.rs` | 每批都加错误变体 | 同上 |
| `crates/roostbot-store/src/lib.rs` | 每批都加 trait 与 re-export | 同上 |

这次五个批次合并，**每次花 20–40 分钟解冲突**，绝大多数冲突都在这四个文件。

### 建议的改法（半天）

1. 每个模块暴露自己的路由装配：
   ```rust
   // crates/roostbot-api/src/routes/artifacts.rs
   pub fn routes() -> Router<AppState> { ... }
   ```
   `contract.rs` 退化成 `Router::new().merge(...)` 的列表，冲突面降到一行。
2. `AppState` 改成分组字段：`stores: Stores`（内部再分 thread/workspace/artifact/mcp/user），
   新模块加在分组内而不是顶层。
3. 错误变体按模块分 enum（`ArtifactError` / `McpError`），`ApiError` 只保留跨域的那几个。

这三条不改也不会错，但**每个新批次都要付一次冲突税**。等批次 3 合并完再做，成本最低。

---

## 5. 如果要继续并行，推荐四条流

| 流 | 模块 | 说明 |
|---|---|---|
| S1 | skills + memory + memo + knowledge | 复用 `CompositeFs` 挂载设计，一次做完 |
| S2 | public + share-links | 挂 artifacts，二十分钟的活 |
| S3 | bots + rooms + dm | 新表 `bots`，与其它簇零耦合 |
| S4 | market-data 代理 | 纯外部转发 + 缓存，无内部依赖 |

四条流互不重叠，可以同时开四个工作树。**但先做 §4 的枢纽文件拆分**，否则四条流的合并成本会吃掉并行收益。

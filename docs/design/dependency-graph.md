# 依赖图（workspace / API 内部）

> 生成：`node scripts/gen-dependency-graph.mjs`（只含 workspace 内部普通依赖，省略外部 crate / dev-deps）
> 更新：2026-11-30，main `5d7d94b`

## 1. crate 级依赖

```mermaid
flowchart LR
  subgraph harness["harness（通用 agent 运行时）"]
    p_roostbot_agent["roostbot-agent"]
    p_roostbot_client["roostbot-client"]
    p_roostbot_compaction["roostbot-compaction"]
    p_roostbot_core["roostbot-core"]
    p_roostbot_protocol["roostbot-protocol"]
    p_roostbot_telemetry["roostbot-telemetry"]
    p_roostbot_wire["roostbot-wire"]
  end
  subgraph platform["platform（身份/计费/模型）"]
    p_roostbot_billing["roostbot-billing"]
    p_roostbot_config["roostbot-config"]
    p_roostbot_grant["roostbot-grant"]
    p_roostbot_identity["roostbot-identity"]
    p_roostbot_models["roostbot-models"]
    p_roostbot_vault["roostbot-vault"]
  end
  subgraph domain["domain（金融）"]
    p_roostbot_finance_tools["roostbot-finance-tools"]
    p_roostbot_market["roostbot-market"]
    p_roostbot_market_stream["roostbot-market-stream"]
  end
  subgraph runtime["runtime（执行面/存储/帧）"]
    p_roostbot_db["roostbot-db"]
    p_roostbot_exec["roostbot-exec"]
    p_roostbot_frame["roostbot-frame"]
    p_roostbot_frame_nats["roostbot-frame-nats"]
    p_roostbot_frame_redis["roostbot-frame-redis"]
    p_roostbot_mcp_overlay["roostbot-mcp-overlay"]
    p_roostbot_patch["roostbot-patch"]
    p_roostbot_policy["roostbot-policy"]
    p_roostbot_providers["roostbot-providers"]
    p_roostbot_sandbox["roostbot-sandbox"]
    p_roostbot_store["roostbot-store"]
    p_roostbot_tools["roostbot-tools"]
  end
  subgraph app["apps（装配与 HTTP）"]
    p_roostbot_api["roostbot-api"]
    p_roostbot_gateway["roostbot-gateway"]
    p_roostbot_server["roostbot-server"]
    p_roostbot_worker["roostbot-worker"]
  end
  p_roostbot_identity --> p_roostbot_store
  p_roostbot_store --> p_roostbot_agent
  p_roostbot_store --> p_roostbot_core
  p_roostbot_store --> p_roostbot_db
  p_roostbot_store --> p_roostbot_protocol
  p_roostbot_agent --> p_roostbot_core
  p_roostbot_agent --> p_roostbot_telemetry
  p_roostbot_protocol --> p_roostbot_core
  p_roostbot_wire --> p_roostbot_agent
  p_roostbot_wire --> p_roostbot_core
  p_roostbot_wire --> p_roostbot_protocol
  p_roostbot_db --> p_roostbot_core
  p_roostbot_db --> p_roostbot_protocol
  p_roostbot_models --> p_roostbot_agent
  p_roostbot_models --> p_roostbot_providers
  p_roostbot_providers --> p_roostbot_agent
  p_roostbot_finance_tools --> p_roostbot_agent
  p_roostbot_finance_tools --> p_roostbot_core
  p_roostbot_finance_tools --> p_roostbot_tools
  p_roostbot_tools --> p_roostbot_agent
  p_roostbot_tools --> p_roostbot_core
  p_roostbot_tools --> p_roostbot_exec
  p_roostbot_tools --> p_roostbot_policy
  p_roostbot_tools --> p_roostbot_telemetry
  p_roostbot_exec --> p_roostbot_policy
  p_roostbot_market_stream --> p_roostbot_market
  p_roostbot_mcp_overlay --> p_roostbot_core
  p_roostbot_mcp_overlay --> p_roostbot_exec
  p_roostbot_mcp_overlay --> p_roostbot_policy
  p_roostbot_client --> p_roostbot_core
  p_roostbot_client --> p_roostbot_protocol
  p_roostbot_api --> p_roostbot_agent
  p_roostbot_api --> p_roostbot_billing
  p_roostbot_api --> p_roostbot_compaction
  p_roostbot_api --> p_roostbot_core
  p_roostbot_api --> p_roostbot_db
  p_roostbot_api --> p_roostbot_exec
  p_roostbot_api --> p_roostbot_finance_tools
  p_roostbot_api --> p_roostbot_frame
  p_roostbot_api --> p_roostbot_frame_nats
  p_roostbot_api --> p_roostbot_frame_redis
  p_roostbot_api --> p_roostbot_grant
  p_roostbot_api --> p_roostbot_identity
  p_roostbot_api --> p_roostbot_market
  p_roostbot_api --> p_roostbot_market_stream
  p_roostbot_api --> p_roostbot_mcp_overlay
  p_roostbot_api --> p_roostbot_models
  p_roostbot_api --> p_roostbot_policy
  p_roostbot_api --> p_roostbot_protocol
  p_roostbot_api --> p_roostbot_providers
  p_roostbot_api --> p_roostbot_sandbox
  p_roostbot_api --> p_roostbot_store
  p_roostbot_api --> p_roostbot_telemetry
  p_roostbot_api --> p_roostbot_tools
  p_roostbot_api --> p_roostbot_vault
  p_roostbot_api --> p_roostbot_wire
  p_roostbot_compaction --> p_roostbot_agent
  p_roostbot_compaction --> p_roostbot_core
  p_roostbot_compaction --> p_roostbot_telemetry
  p_roostbot_frame --> p_roostbot_core
  p_roostbot_frame --> p_roostbot_protocol
  p_roostbot_frame_nats --> p_roostbot_core
  p_roostbot_frame_nats --> p_roostbot_frame
  p_roostbot_frame_nats --> p_roostbot_protocol
  p_roostbot_frame_redis --> p_roostbot_core
  p_roostbot_frame_redis --> p_roostbot_frame
  p_roostbot_frame_redis --> p_roostbot_protocol
  p_roostbot_grant --> p_roostbot_core
  p_roostbot_grant --> p_roostbot_policy
  p_roostbot_sandbox --> p_roostbot_exec
  p_roostbot_sandbox --> p_roostbot_policy
  p_roostbot_sandbox --> p_roostbot_telemetry
  p_roostbot_vault --> p_roostbot_core
  p_roostbot_vault --> p_roostbot_store
  p_roostbot_vault --> p_roostbot_tools
  p_roostbot_server --> p_roostbot_api
  p_roostbot_server --> p_roostbot_core
  p_roostbot_server --> p_roostbot_db
  p_roostbot_server --> p_roostbot_market_stream
  p_roostbot_server --> p_roostbot_sandbox
  p_roostbot_server --> p_roostbot_telemetry
  p_roostbot_gateway --> p_roostbot_core
  p_roostbot_gateway --> p_roostbot_db
  p_roostbot_gateway --> p_roostbot_grant
  p_roostbot_gateway --> p_roostbot_policy
  p_roostbot_gateway --> p_roostbot_protocol
  p_roostbot_gateway --> p_roostbot_store
  p_roostbot_gateway --> p_roostbot_telemetry
  p_roostbot_gateway --> p_roostbot_vault
  p_roostbot_worker --> p_roostbot_api
  p_roostbot_worker --> p_roostbot_core
  p_roostbot_worker --> p_roostbot_db
  p_roostbot_worker --> p_roostbot_store
  p_roostbot_worker --> p_roostbot_telemetry
  classDef hub fill:#7c3aed,color:#fff,stroke:#4c1d95;
  class p_roostbot_api hub;
```

读法：

- **harness**（core/protocol/agent/telemetry/compaction/wire/client）只往下依赖，没有业务 crate。
- **platform** 里 `identity` 只依赖 `store`；`billing` / `models` 不依赖 API；`config` / `patch` 目前没有消费者。
- **domain** 的 `market` 独立；`finance-tools` 依赖 `tools` 运行时，但 `tools` 不依赖金融。
- **api 是装配枢纽**：上述所有层都被它直接依赖；`server` / `worker` 只依赖 api 及少量基础设施。
- **gateway** 是独立服务边界：只依赖 core/store/db/grant/policy/vault，不依赖 api。

## 2. API 内部：AppState 是第二个枢纽

```mermaid
flowchart TD
  router["router / contract"] --> routes["routes::modules()"]
  routes --> packs["packs::modules()"]
  packs --> corepack["packs::core"]
  packs --> finpack["packs::finance"]
  finpack --> finroutes["finance::routes (market / market_data / market_ashare / market_indicators / market_ws)"]
  finroutes --> routes_types["routes::{Route, Module, route}"]
  finroutes --> appstate["state::AppState"]
  appstate --> admission
  appstate --> artifacts
  appstate --> browser
  appstate --> browser_egress
  appstate --> browser_frames
  appstate --> browser_history
  appstate --> browser_lease
  appstate --> browser_mcp
  appstate --> browser_snapshot
  appstate --> cancels
  appstate --> catalog
  appstate --> command_jobs
  appstate --> gateway_mod["gateway"]
  appstate --> mcp_oauth
  appstate --> mcp_surface
  appstate --> ptc_runs
  appstate --> runs
  appstate --> sandbox
  appstate --> sec_fetch
  appstate --> secrets
  appstate --> workspace_names
```

`finance` 路由只要拿到 `Route` + `AppState` 就能编译；问题是这两个类型都在
`roostbot-api` 里，而 `roostbot-api` 又要调用 `packs::modules()` 注册路由。

## 3. 阶段 2 的循环依赖

```mermaid
flowchart LR
  pack["roostbot-pack-finance（目标）"] -. "需要 Route / AppState" .-> apicore["roostbot-api-core（缺失）"]
  api["roostbot-api"] --> pack
```

如果让 pack 直接依赖 api：

```mermaid
flowchart LR
  pack["roostbot-pack-finance"] --> api["roostbot-api"]
  api --> pack
```

这就是循环。`Route` 的字段是 `fn() -> MethodRouter<AppState>`，搬 `Route` 必然搬
`AppState`；`AppState` 又引用上图的 20 多个 API 模块，所以不能只 `git mv` 一个文件。

## 4. 目标形态（#259）

```mermaid
flowchart LR
  apicore["roostbot-api-core
Route / Module / AppState"] --> infra["core / store / tools / sandbox / vault"]
  pack["roostbot-pack-finance"] --> apicore
  pack --> market["roostbot-market"]
  pack --> ft["roostbot-finance-tools"]
  api["roostbot-api"] --> apicore
  api --> pack
```

完成后再把 `pack` 从 `roostbot-api` 的依赖里拿掉，边界 CI 加一条：
`roostbot-api` 不得依赖任何 `roostbot-pack-*`。

## 5. 维护

```
node scripts/gen-dependency-graph.mjs > /tmp/deps.mmd
```

脚本只读取 `cargo metadata`，不需要编译；新增 workspace crate 会自动出现在图里。

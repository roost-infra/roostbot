# Harness / Platform / Domain 三层拆分方案（v2）

> 状态：设计稿（待评审）
> 关联：ADR 0029（harness vs domain pack）、ADR 0012（进程拓扑）、ADR 0024（gateway 授权）、
> #192/#229–#244（计费、认证、设置、模型、集成、画像等业务缺口）
> 前置：当前 14 个 PR 合并完再进入实施；本文只定边界与顺序。

---

## 1. 为什么要重做分层

现在的分层是**技术层**：

```
crates/roostbot-agent      循环
crates/roostbot-tools      工具
crates/roostbot-api        路由 + 业务
apps/web/src/pages/*       页面
```

金融、计费、认证、设置、集成、投资画像**都散在技术层里**。第一个领域这样做没问题，
但第二块业务（coding / media）或第二个租户形态会把 harness 变成
`if domain == finance` / `if product == dslpha` 的集合。

ADR 0029 只拆了 "harness vs domain pack"，还缺一层：**平台业务**
（计费、身份、设置、模型接入、集成）既不是 harness，也不该塞进领域包。

## 2. 三层定义

```
┌──────────────────────────────────────────────┐
│ Domain packs（可选、可启停）                   │
│   finance / media / coding …                   │
│   tools, artifacts, routes, web pages,         │
│   skills, prompts, jobs, settings sections     │
├──────────────────────────────────────────────┤
│ Platform modules（跨领域业务基础设施）           │
│   identity/org, billing(Console client),       │
│   settings/preferences, model access,          │
│   integrations/IM, notifications               │
├──────────────────────────────────────────────┤
│ Harness（通用 agent 运行时）                    │
│   loop, messages, tools runtime, approvals,    │
│   sessions/SSE, jobs, artifact envelope,       │
│   sandbox, storage traits, tenancy context     │
└──────────────────────────────────────────────┘
```

规则：

1. **Harness 不 import domain pack**，也不 import 具体业务 crate。
2. **Platform module 依赖 harness 契约**，不反向依赖 domain pack。
3. **Domain pack 依赖 harness + platform 的稳定接口**，不能直接改 harness 循环/表。
4. **依赖方向只向下**；`cargo tree` 与 CI 边界检查强制。

## 3. Harness 契约（阶段 0 必须先冻结）

### 3.1 HarnessApi

pack/platform 注册能力的唯一入口：

```rust
trait HarnessApi {
    fn register_tools(&self, tools: Vec<ToolSpec>);
    fn register_artifacts(&self, types: Vec<ArtifactType>);
    fn register_routes(&self, routes: Vec<Route>);
    fn register_prompts(&self, segments: Vec<PromptSegment>);
    fn register_skills(&self, dir: PathBuf);
    fn register_jobs(&self, types: Vec<JobType>);
}
```

启动时按 manifest 装配；`ROOSTBOT_PACKS=finance` 或 `ROOSTBOT_MODULES=billing,auth` 选择启用。
编译期注册，不做热插拔。

### 3.2 通用上下文

```rust
struct TurnContext {
    user_id: UserId,
    org_id: Option<OrgId>,
    roles: RoleSet,
    workspace_id: Option<WorkspaceId>,
    pack: Option<PackId>,
}
```

所有 store trait 必须接受 `TenantContext`；跨 org 查询返回 404（不泄露存在性）。
认证（JWT/JWKS/Console validate）属于 platform，不写进 harness。

### 3.3 UsageSink（计费解耦）

harness 只发**用量事实**，不算钱：

```rust
enum UsageEvent {
    ModelCall { provider, model, input, output, cache_read, cache_write, estimated, byok },
    ToolCall { tool, status, quantity },
    SandboxRun { provider, cpu, memory_gb, seconds, tier },
    Subagent { run_id, usage },
}

trait UsageSink { async fn record(&self, event: UsageEvent); }
```

Platform `billing` 模块实现 sink：汇总成 Console release / sandbox usage / settle_pending（#229–#231）。
未启用 billing 时 sink 为空操作。

#### 3.3.1 沙箱用量的区间身份（契约）

沙箱用量的落库/上报身份是**一段已关闭区间**，不是"一个沙箱"：Daytona 的 `create`
会唤醒同名沙箱、Docker 用固定容器名，`stop → start`（resume）复用同一个
`sandbox_id`。因此：

- `sandbox_runs` 主键是 `(provider, sandbox_id, started_at)`——一段区间一行；
  `started_at` 是控制面每次起沙箱时写下的起跑时刻，同一区间重试写入不变。
- Console `POST /internal/v1/usage/sandbox` 用同一身份做幂等：
  `Idempotency-Key: roostbot:<provider>:<sandbox_id>:<started_at_millis>`
  （body 的 `idempotency_key` 同值）。一段区间最多扣一次；resume 后的新区间
  会拿到新键，不会被上一段的"已结算"吞掉。

原契约只用 `roostbot:<provider>:<sandbox_id>`，无法区分同一沙箱的多段运行，
resume 后的用量会在本地或 Console 侧被静默丢弃。

### 3.4 Artifact / Job 契约

沿用 ADR 0029 的 envelope，并补：

```
ArtifactEnvelope { type, payload, symbol?, source?, as_of?, stale? }
Job protocol: POST /jobs → 202; GET /jobs/{id}; SSE job:<id>#seq; cancel
```

artifact/job 的持久化、SSE、折叠保留由 harness 负责；pack 只声明类型与前端 reader。

### 3.5 Profile / Settings 扩展点

```
trait ProfileProvider { fn segments(&self, ctx) -> Vec<PromptSegment>; }
trait SettingsSection { fn id(&self); fn render(&self, prefs) -> Value; }
```

- 投资画像 = platform? 还是 pack？**归 pack**（领域语义），但存储用 platform 的 preferences。
- 通用设置/外观/对话/模型高级 = platform settings（#237/#238）。
- 设置页由 registry 组合：harness 基础 + platform 段 + pack 段。

## 4. 目标目录

```
crates/
  roostbot-harness/            # 新：HarnessApi、TenantContext、UsageSink、Job/Artifact 协议
  roostbot-agent/              # 保留：循环，不 import 业务
  roostbot-protocol/
  roostbot-core/
  roostbot-store/
  roostbot-sandbox/
  roostbot-tools/              # 只留工具运行时/注册表；具体工具下沉 pack
  platform/
    roostbot-identity/         # JWT/JWKS + org 解析（#232）
    roostbot-billing/          # Console client + settle（#230/#231）
    roostbot-settings/         # preferences/settings schema（#237/#238）
    roostbot-models/           # catalog/provider/roles（#241/#244）
    roostbot-integrations/     # IM/connected apps（#242）
packs/
  finance/
    manifest.toml
    src/{tools,routes}.rs
    web/                       # MarketView / Dashboard / 卡片 / widget
    skills/  prompts/
  media/                       # 阶段 3 POC
apps/{server,worker,gateway,web}
```

迁移不是一次性 `git mv`：先建 `packs/finance` 外壳与注册，再逐步搬，行为不变。

## 5. 前端拆分

```
apps/web/src/harness/          # shell、聊天、设置框架、通用 viewer
apps/web/src/platform/         # account/plan/billing/models/integrations 设置面板
apps/web/src/packs/finance/    # MarketView、Dashboard、ashare widgets、卡片
```

- 页面/导航/设置段由 manifest/registry 发现，不再手写 import。
- `INLINE_ARTIFACT_MAP`、`RETAINED_ARTIFACTS` 改为 pack 声明 + harness 注册。
- 设置页左侧导航 = harness 基础段 + platform 段 + 已启用 pack 段。

## 6. 数据与迁移

- harness 表：threads/messages/runs/artifacts/jobs/approvals，全部带 `org_id`（#232）。
- platform 表：billing settle queue、identity mapping、preferences、model config。
- **pack 不持有迁移**：金融只读市场数据/缓存，不建表；确有需要时由 platform 迁移承载，
  pack 通过 trait 访问。
- Console 是钱包/订单/价格的唯一真相，harness/platform 不建账本（#230/#234/#235）。

## 7. 验收与 CI 边界

新增 `boundary` job：

```
cargo tree -p roostbot-agent -p roostbot-protocol -p roostbot-core \
  | grep -E "packs|roostbot-market|eastmoney|billing" → 必须为空
grep -R "eastmoney|ashare|get_quote|dsalpha_" crates/roostbot-agent crates/roostbot-protocol
  → 必须为空
manifest 校验：pack 声明的 tool/artifact/route/job 全部注册成功
启用/禁用 pack 行为不变（除能力消失外）
```

四层对齐（对应 #239 之前的教训）：

```
L1 路由存在
L2 字段/类型一致
L3 种子数据下返回真实值（非空壳）
L4 保存后刷新/下一回合生效
```

## 8. 实施阶段

### 阶段 0（当前 PR 合并后）
- 本文评审；ADR 0029 补 platform 层
- `roostbot-harness` 契约 crate + boundary CI
- 不动业务代码

### 阶段 1 平台业务（优先，因账单/租户是硬缺口）
- 顺序：#229（逐模型用量）→ #230（Console client）→ #232（auth/org）→
  #237/#238（settings）→ #241/#244（models）→ #231（sandbox 结算）→ #242（IM）
- 每步保持 OSS/未配置时惰性

### 阶段 2 金融 pack
- `packs/finance` 外壳 + manifest；工具/路由/前端逐步搬
- 金融行为零变化；harness 无金融符号
- 前端 registry 接管 MarketView/Dashboard/卡片

### 阶段 3 第二个 pack（media 或 coding）
- 1 工具 + 1 artifact + 1 job；若需要改 agent 循环，说明契约失败，先修契约
- 这是拆分的真正验收

### 阶段 4 进程拆分（仅按信号）
- 媒体转码打满 CPU、行情 WS 限流、渠道限流才拆
- harness 不变，只换 transport

## 9. 风险

| 风险 | 缓解 |
|---|---|
| 大搬家 PR 难 review | 只移动不改逻辑 + 行为测试；按层拆小 PR |
| platform/harness 边界争议 | 用"是否含产品/领域语义"判定；拿不准放 platform |
| pack 需要 DB | 一律走 platform 迁移 + trait；不允 pack 建表 |
| 前端 registry 复杂度 | 先做静态注册，运行时动态加载延后 |
| 与 billing/auth 并行冲突 | 先 platform 后 pack；边界 CI 提前上 |

## 10. 非目标

- 不拆微服务（除非阶段 4 信号成立）
- 不做运行时热插拔/插件市场
- 不让 pack 自带迁移
- 不重写 agent 循环

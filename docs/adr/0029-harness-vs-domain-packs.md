# ADR 0029：harness 与 domain pack 的边界

- 状态：**接受（Accepted，待实施）**
- 日期：2026-11-29
- 关联：#104、#107、#153；ADR 0012（进程拓扑）、ADR 0024（gateway 是授权权威）、
  ADR 0023（thread retry）、ADR 0027（平台技能物化）
- 代码：`crates/roostbot-agent`、`crates/roostbot-tools`、`crates/roostbot-api`、
  `apps/web/src/plugins/`、未来的 `packs/`

## 背景

当前分层是**技术层**：agent 循环、工具、路由、前端页面各一层；领域（金融）在每一层里
都有代码。第一个领域（金融）这样写是合理的，第二个领域（剪辑/媒体）会把它变成
「harness 里到处是 `if domain == finance`」。

领域要加的三种东西，harness 现在没有稳定入口：

1. **工具 + artifact 类型**（行情卡、K 线、盘口；媒体包要视频预览/时间线）
2. **长任务**（剪辑渲染、回测、批量拉数）：提交 → 进度 → 产物，不是一次请求-响应
3. **权限/密钥 scope**（行情源 key、对象存储、媒体许可证），要经 gateway 的 grant

## 决策

**保持一个可部署单元，内部拆成 harness + domain packs，先拆契约、不拆进程。**

### 1. Harness 只认 manifest

```
packs/<name>/
  manifest.toml        # 唯一入口，harness 启动时读
  src/                 # 可选：Rust 工具实现（编译进同一二进制）
  skills/              # SKILL.md，走现有物化机制（ADR 0027）
  prompts/             # 领域 system 片段
  web/                 # 前端插件：页面 / widget / artifact 卡片
```

`manifest.toml` 的稳定字段（新增字段向后兼容）：

```toml
name = "finance"
version = "0.1.0"

[harness]
min_contract = 1                 # pack 依赖的 harness 契约版本

[[tools]]
name = "get_quote"               # 与 ToolSpec 同名
effects = ["read_only"]          # 并行 / 审批 / 沙箱要求走 ToolEffects
artifact = "quote"               # 可选：产出的 artifact 类型

[[artifacts]]
type = "quote"
card = "QuoteCard"               # 前端注册名
persist = true                   # 回合折叠后是否保留（对应 RETAINED_ARTIFACTS）

[[routes]]
method = "GET"
path = "/api/v1/market-data/ashare/breadth"

[[jobs]]
type = "media.render"            # 长任务类型；harness 提供提交/进度/取消
timeout_s = 3600

[permissions]
grants = ["market.read"]         # 经 gateway 签发
vault = ["market.api_key"]       # gateway 解密后注入
```

规则：

- **harness 不 import 任何 pack 的类型**；pack 只经 `HarnessApi` 注册。
- **pack 不直接写表**：读写走 harness 的 store trait；迁移仍归 api（ADR 0012 单写者）。
- **artifact 形状是契约**：pack 定义 `type` + 前端 reader；harness 只管透传与持久化。
- **job 是 harness 能力**：pack 只声明类型与超时，进度帧/产物/取消由 harness 统一。
- **权限是声明式的**：pack 只写 manifest，grant/vault 作用域由 harness + gateway 校验。

### 2. 前端同样按 pack 注册

现有 `apps/web/src/plugins/registry.ts`、`INLINE_ARTIFACT_MAP`、
`WidgetRegistry` 已经是插槽；补两件事：

- artifact 卡片注册改为读 pack 的 `artifacts[]`（不再手写 map）
- 页面/导航条目由 pack `web/` 提供，`plugins/registry.ts` 只做发现

### 3. 实施顺序

```
阶段 0  契约：HarnessApi、manifest schema、artifact envelope、job 协议（文档 + 类型）
阶段 1  金融搬进 packs/finance（行为不变，纯注册化）；harness 里不再出现金融符号
阶段 2  最小第二 pack（media POC：一个 ffmpeg 工具 + video artifact + render job），
        验证扩展点
阶段 3  按压力信号拆进程：media 渲染 worker / market-data；harness 不变
```

阶段 2 是真正的验收：如果媒体包需要改 harness 的 agent 循环，说明契约没抽对。

## 代价

- 多一层 manifest 与注册代码；小领域会觉得“形式大于内容”。
- artifact/job 契约一旦发布就要向后兼容，改形状要走版本。
- 金融搬移期间会产生大量“只移动、不改逻辑”的 diff，review 成本高。

## 非目标

- **现在不拆微服务**：领域隔离不是当前瓶颈（瓶颈是回合并发与沙箱），拆服务只会增加
  网络、密钥、部署与单写者破坏的成本。
- 不引入动态加载/热插拔 pack（编译期注册即可；插件市场是另一条线）。
- 不让 pack 自带数据库迁移；迁移仍归 api。

## 何时重估

- 第二个 pack 接入时仍需要改 harness 核心（契约失败）→ 重做 manifest 设计；
- media worker 打满宿主 CPU/GPU → 按 ADR 0012 拆独立进程；
- 某个 pack 需要独立发布节奏（外部合规/许可证）→ 再谈二进制/服务拆分。

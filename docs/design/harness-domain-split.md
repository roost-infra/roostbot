# Harness / Domain Pack 拆分清单（金融先行）

配套 ADR 0029。目标：**harness 里不再出现金融符号**；金融成为第一个 `packs/finance`，
再用一个媒体 POC 验证扩展点。

## 1. 现状：金融代码散在五层

| 层 | 位置 | 内容 | 归属 |
|---|---|---|---|
| 数据适配 | `crates/roostbot-market/src/*`（eastmoney / multisource / quote / panels / indicators / clist / parse / cache / error） | 东方财富/腾讯/新浪链、clist、指标计算、TTL | **pack（可保留 crate，由 pack 依赖）** |
| 工具 | `crates/roostbot-tools/src/market.rs`（`get_quote` / `get_daily_prices` / `get_market_overview`） | 工具 schema、artifact 形状、卡片契约 | **pack** |
| 工具接线 | `crates/roostbot-api/src/market/mod.rs`、`market_tools.rs`、`market_data.rs` | provider 选择、原生/代理门禁、artifact 透传 | **harness（provider 抽象）+ pack（具体适配）** |
| 路由 | `crates/roostbot-api/src/routes/market.rs`、`market_data.rs`、`market_ashare.rs`、`market_ws.rs`、`research.rs`、`news.rs` | REST/WS 端点 | **pack** |
| 前端 | `apps/web/src/pages/MarketView/**`、`apps/web/src/pages/Dashboard/**`（ashare widgets / presets / hooks / utils） | 行情页、A 股看板 9 个 widget、TradingView | **pack web/** |
| 卡片 | `apps/web/src/pages/ChatAgent/components/charts/InlineArtifactCards.tsx`、`cardReaders.ts` | artifact type → 卡片 | **pack 声明 + harness 注册** |
| 提示词 / 技能 | 系统提示片段、`load_skill` 暴露的平台技能 | 金融分析习惯 | **pack prompts/ + skills/** |
| 行情 WS | `crates/roostbot-market-stream`, `apps/web/src/pages/MarketView/hooks/useMarketDataWS.ts` | 实时推送 | **pack（阶段 3 可拆进程）** |

## 2. Harness 需要先补的契约（阶段 0）

1. **`HarnessApi`**：pack 注册 tools / artifacts / routes / jobs / prompts / skills 的唯一入口；
   启动时按 manifest 装配，禁用/启用 pack 不改核心代码。
2. **Artifact envelope**：
   ```
   { type, payload, symbol?, source?, as_of?, stale? }
   ```
   harness 负责持久化、SSE 透传、折叠保留（`RETAINED_ARTIFACTS` 改为读 pack 的
   `artifacts[].persist`）。
3. **Job 协议**（媒体必需，金融回测/批量拉数也用）：
   ```
   POST /jobs {type, input} → 202 {job_id}
   GET  /jobs/{id}          → {status, progress, artifacts[], error?}
   SSE  job:<id>#<seq>      → progress 帧
   POST /jobs/{id}/cancel
   ```
   产物走 artifact envelope；大文件放工作区/对象存储，不进 context。
4. **权限声明**：manifest `permissions.grants` / `permissions.vault`；harness 起回合时
   与 gateway 的 grant 作用域求交（ADR 0024）。
5. **pack 生命周期**：编译期注册（不热插拔）；`ROOSTBOT_PACKS=finance,media` 选择启用。

## 3. 金融搬移清单（阶段 1，行为不变）

- [ ] `packs/finance/manifest.toml`：3 个工具 + 4 个 artifact（quote / stock_prices /
      market_overview / market_indices）+ 6 条 routes + 2 个 prompts
- [ ] 把 `roostbot-tools/src/market.rs` 移到 `packs/finance/tools.rs`，harness 只留注册
- [ ] `roostbot-api/src/routes/market*.rs` 移到 `packs/finance/routes/`，`routes/mod.rs`
      只 include 已启用 pack 的路由
- [ ] `apps/web/src/pages/{MarketView,Dashboard}/**` 的金融部分移入 `packs/finance/web/`；
      `plugins/registry.ts` 只做发现
- [ ] `INLINE_ARTIFACT_MAP` 由 pack 注册；`RETAINED_ARTIFACTS` 读 manifest 的 `persist`
- [ ] `market_tools.rs` 的 provider 门禁保留在 harness（`MarketProvider` trait 是 harness
      抽象），具体 Eastmoney/腾讯/新浪实现留 `roostbot-market` crate，由 pack 依赖
- [ ] 生成契约：`contract/implemented-routes.json` 仍包含 pack 路由；dump 时按启用 pack 汇总
- [ ] 验收：金融行为零变化；`grep` harness 的 `crates/roostbot-{agent,api}` 不再出现
      `eastmoney` / `get_quote` / `ashare` 等金融符号

## 4. 媒体 POC（阶段 2，验证扩展点）

最小范围：

- 1 个工具 `media.render`（ffmpeg 合成：图片序列 → mp4）
- 1 个 artifact `video`（前端 `<video>` 卡片 + 右侧播放器）
- 1 个 job 类型 `media.render`（进度 0-100、产物 mp4、可取消）
- 1 个权限 `media.storage`（对象存储/工作区根）

如果实现它需要改 `roostbot-agent` 的循环或 `roostbot-api` 的会话模型，说明契约没抽对，
先修契约再继续。

## 5. 部署拆分触发条件（阶段 3）

| 信号 | 拆分 |
|---|---|
| 媒体转码打满宿主 CPU/GPU | media render worker（独立镜像，带 ffmpeg） |
| 行情 WS 连接/上游限流压垮主 API | market-data 进程（ADR 0012 已预留） |
| 渠道外部限流 | channels 进程 |

拆分时 harness 不变：进程边界只换 transport，manifest 与路由表不变。

## 6. 不做的事

- 现在不按领域拆服务、不引入消息队列；
- 不让 pack 建表/迁移；
- 不做运行时动态加载（编译期注册即可）。

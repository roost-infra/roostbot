# 前端性能：dsalpha 慢在哪，我们怎么做

> 数据来自 `apps/web/dist`（构建产物）、`apps/web/src/**`（代码）与 `dsalpha` 的同类实现。
> 目的：**不把已知的性能债复制到新前端**，并给出可验收的数字目标。

## 结论：慢分三类，原因各不相同

| 类别 | 现象 | 主因 |
|---|---|---|
| **首屏** | 打开对话页要等 | ~700 KB gzip 的关键 JS + 服务端历史投影串行等待 |
| **长线程** | 越聊越卡、滚动掉帧 | **没有虚拟化**，已加载消息全部挂 DOM |
| **流式** | 字出得比模型慢、成块 | 服务端 100ms 合并窗口 + 前端"故意落后 0.45s"的揭示策略 |

## 实测数据（dsalpha 构建产物）

```
dist 总大小          25 MB
JS（>20KB 块）       14.7 MB raw / 4.4 MB gzip
入口 index.js        812 KB raw / 254 KB gzip
聊天页关键依赖        MessageList 123KB + vendor-markdown 179KB
                     + vendor-charts 165KB ≈ 700 KB gzip 才能上屏
其他大块              elkjs 1.4MB · exceljs 831KB · PdfViewer 694KB
                     · cytoscape 425KB · en-US 语言包 300KB（均懒加载）
```

## 逐项机制（带出处）

### 1. 没有虚拟化 —— 长线程的根本原因

```tsx
// apps/web/src/pages/ChatAgent/components/MessageList.tsx:389
{items.map((item) => { ... })}
```

**所有已加载的消息都留在 DOM 里**。它做了分页加载（`OlderHistoryRow` + IntersectionObserver），
但加载过的旧页**不回收**。每条消息还带 markdown（多块）、可能的图表 canvas、framer-motion 包装。

500 条消息 ≈ 数千 DOM 节点 + 若干 canvas → 滚动、布局、reconcile 全部线性变慢。

### 2. 流式被"两处"故意放慢

**服务端合并窗口**（dsalpha）：

```python
# src/utils/stream_coalescing.py
COALESCE_WINDOW_S = 0.1     # 100ms
COALESCE_MAX_CHARS = 512
```

delta 在服务端按 100ms 窗口合并 → 更新频率上限 10 次/秒、且加 ≤100ms 延迟。

**前端揭示节奏**：

```ts
// src/components/ui/animated-text.ts
TICK_MS = 32              // 最多 31 fps 重绘
TARGET_LAG_S = 0.45       // 故意落后流 0.45 秒再追赶
MAX_PACE = 2.5            // 最多 2.5 倍到达速率
```

注释里写着：旧版固定节奏会落后 2–3 秒，他们为此改成自适应追赶。
**设计目标是"平滑"，代价是永远比模型慢约 0.45 秒。**

### 3. 历史加载的串行等待

前端要等 replay 端点返回才能渲染，而 replay 是：

```
checkpoint 分支走查（递归 SQL）
  → 逐 turn 投影（checkpoints + queries + responses + provenance + 账本）
  → 存下来的 lines 命中才算快；投影代码一变全部重算
```

代码注释自认过这个卡顿（`checkpoint_helpers.py`）：

> the in-process walk decodes every checkpoint of the thread **on the event loop,
> the stall the SQL walk exists to remove**

### 4. SSE 被代理缓冲（部署面）

dsalpha 给部分路由加了 `X-Accel-Buffering: no`，但漏一条就会"整段流缓冲到结束"。
**我们自己的 SSE 路由原本也漏了**——已修（`4e7d1ce`）。

## 我们的做法

| 项 | 做法 | 状态 |
|---|---|---|
| SSE 头 | `Cache-Control: no-cache` + `X-Accel-Buffering: no` | ✅ 已修 |
| 服务端合并窗口 | **不合并**，delta 到即发（前端自己按帧批处理）| ✅ 本来就是 |
| 历史读取 | SQL 侧游标分页（`after` / `before`），一页 `limit+1` 行 | 🟡 进行中（agent）|
| 模型上下文 | 窗口读（尾部 2200 条 + 会话级 system），每回合只读一次 | ✅ 已做 |
| 流式指标 | TTFT / chunk gap p50/p95 / chars/s / model vs tool 时间 | 🟡 进行中（agent）|
| 前端虚拟化 | 只渲染可视窗口（行高可测，滚动用 IntersectionObserver 触发翻页）| ❌ 待做 |
| 揭示策略 | 到达即显示（不落后）；动画可关；最大滞后 ≤100ms | ❌ 待做 |
| 首屏预算 | 聊天页关键路径 ≤ 500 KB gzip（含 markdown；图表懒加载）| ❌ 待做 |

## 验收指标（写进 CI/冒烟）

| 指标 | 目标 | 来源 |
|---|---|---|
| TTFT（POST → 首字） | p95 < 800ms（不含模型自身首包）| 流式指标 |
| chunk gap | p95 < 150ms（无合并窗口时应接近模型间隔）| 流式指标 |
| 历史第一页 | < 100ms（本地 PG，5000 条线程）| 分页单测/冒烟 |
| 长线程 DOM | 可视窗口 + 缓冲 ≤ 200 条 | 前端测试 |
| 聊天页首屏 JS | ≤ 500 KB gzip | `pnpm build` 的 critical-path 检查（已有 500KB 上限）|

## 不做的事

- **不抄服务端合并窗口**：它的收益是省 SSE 事件数，代价是延迟；我们的帧本来就小，
  要节流应该在前端（一帧一批），而不是在链路上。
- **不抄固定节奏打字机**：它让"快模型"看起来慢；要做也只在"可关闭、滞后 ≤100ms"的前提下做。
- **不追求首屏最小**：先把会话页跑通；拆包优化放在指标可见之后。

## 关联文档

- `docs/design/web-app.md`：工程怎么跑、协议边界目录
- `docs/design/web-compat-matrix.md`：REST 模块 × 形状差异与工作量

# 前端工程（`apps/web`）

## 它是什么

dsalpha `web/` 的 **fork**（React 19 + Vite + TanStack Query + Radix），
目标：**跑在我们的 Rust 后端上**，然后逐步改。

不搬的部分：`dist/`、`node_modules/`、`landing/`（营销站）、`e2e/`（Playwright，
依赖 dsalpha 后端，不迁）。

## 本地跑

```bash
cd apps/web
pnpm install
pnpm dev            # 默认把 /api 代理到 127.0.0.1:8000（见 vite.config.js）
```

后端：

```bash
cargo run -p roostbot-server     # 需要 DATABASE_URL；内存模式只能跑 /health
```

## 协议边界（唯一规则）

```
src/lib/roostbot/    ← 整个前端里只有这里知道后端长什么样
  endpoints.ts         路径常量（其它地方不许出现 /api/v1 字面量）
  projectFrame.ts      Frame → 前端事件
  projectHistory.ts    items → ChatMessage[]
```

三条硬规则见 `apps/web/src/lib/roostbot/README.md`：纯函数、不补偿、不扩散。

## 和 dsalpha 的差别（要逐条改的地方）

| 项 | dsalpha | 我们 |
|---|---|---|
| 历史 | `GET /threads/{id}/messages/replay`（SSE） | `GET /threads/{id}`（items 分页）|
| 发消息 | `POST /threads/{id}/messages` → SSE | → 202 + `Content-Location`，再订阅 `/events` |
| 事件源 | LangGraph checkpoint 投影出的事件 | typed `Frame`（items 驱动）|
| 鉴权 | Supabase Bearer JWT | 我们的 JWKS（`aud=authenticated`，与 Supabase 同形）|
| 缺的能力 | orders / claude-code / insights / 部分行情 | 用 `GET /features` 关掉对应页面 |

## 什么时候拆成独立仓库

判据：**连续 3 个批次适配层没改动**。届时：

```bash
git subtree split -P apps/web -b web-main
```

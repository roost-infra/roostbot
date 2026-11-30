# 契约目录

前端将同期重写（ADR 0008），所以这里的内容从"必须逐条兼容的契约"降级为**行为参考清单**：
用来确认"新前端要的功能，后端有没有对应实现"，不再作为 CI 硬预算（`enforced: false`）。

| 文件 | 是什么 | 谁生成 |
|---|---|---|
| `api-contract.json` | web 实际调用的每一条后端接口（方法 + 路径 + 调用点） | `scripts/sync-contract.mjs`，输入是 dsalpha 的调用点提取 |
| `implemented-routes.json` | 后端已实现的路由 | `cargo run -p roostbot-server -- --dump-routes` |
| `coverage-budget.json` | 缺口数与是否强制（`enforced`） | 人工 |
| `fixtures/*.json` | **前端期望的响应形状**（字段名 + 类型），`required` 段参与 CI | 人工，从 dsalpha 的 TS interface 手写，**不从后端生成** |
| `transcripts/*.json` | `Model` trait 边界的录制回放：请求、流式片段、响应、usage（普通回合 / 工具调用 / 审批中断） | `ROOSTBOT_MODEL_MODE=record`，或 `regenerate_transcripts`（引擎行为 fixture） |
| `usage.md` | `Usage` / `Usage.model_usage[]` 的线上形状、默认值、估算与子代理归集规则、计价去重口径（issue #229） | 人工，与 ADR 0038 / `docs/design/model-usage.md` 同源 |

`fixtures` 由 `apps/server/tests/shape_contract.rs` 校验：真实响应的 keys 必须
⊇ `required` 里的 keys（多字段允许），缺一个就红。`optional` 段记录 P2/P3 的
目标字段，暂不校验。

## 契约变更放哪里

本目录记的是**路由清单与响应形状**，不重复记请求体：

| 变更 | 落点 |
|---|---|
| 新增 / 修改**路由** | `implemented-routes.json` 由 `--dump-routes` 重新导出；`api-contract.json` 由 `sync-contract.mjs` 重跑 |
| 新增 / 修改**响应键** | `fixtures/<module>.json` 手写（`required` 参与 CI） |
| **请求体字段 / 校验规则 / 错误码语义** | `docs/contracts/*.md`（全局约定）与 `docs/design/*.md`（设计与取舍） |

同一批接口改动要**同时**更新对应落点；请求体不进 fixture，避免与 `docs/contracts`
两份真相漂移。

## 为什么这样设计

- **路由只有一份真相**：`crates/roostbot-api/src/contract.rs` 的 `ROUTES` 表既构建 axum Router，
  也通过 `--dump-routes` 导出，所以"实现了什么"和"CI 校验的清单"不可能漂移。
- **路径参数归一化**：`{thread_id}` 与 `{id}` 都折叠成 `{}` 再比对，避免因为改名误报。
- **外部路径单独归类**：`/sb/`（Supabase）、`/console-api/`（Roost Console）、`/relay/`、
  以及少数与后端共前缀但由平台提供的 `/api/auth/*`，都放进 `api-contract.json` 的 `external`，
  不计入缺口 —— 否则它们会永远挂在"未实现"里。

## 日常怎么用

```bash
just contract        # 重新导出已实现路由 + 跑校验
just contract-check  # 只跑校验
```

输出会给出：覆盖率、缺口总数、按前缀分组的缺口、以及前 10 条缺口及其在 web 源码里的调用点。
**实现一批接口后，把 `coverage-budget.json` 的 `max_missing` 调小**，同一个 PR 里完成。

## 什么时候需要重新生成 `api-contract.json`

dsalpha 的 `web/` 有改动时：

1. 在 dsalpha 仓库重新提取调用点（见 `dsalpha-rust-rewrite/tools/` 与 `data/client_calls.json`）；
2. `node scripts/sync-contract.mjs <client_calls.json> contract/api-contract.json`；
3. 看 diff：新增的接口就是后端要补的，删除的是可以不管的。

## 局限

- 清单来自**静态提取**，动态拼接的 URL（WebSocket、iframe、`path:path` 静态资源）可能不在里面；
  这些在实现时以 dsalpha 的路由表为准（`dsalpha-rust-rewrite/01-接口总表.md`）。
- `method` 有时靠上下文推断，个别条目可能不准；发现不对就改提取器，不要手改 JSON。

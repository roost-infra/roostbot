# ADR 0041：套餐 / 用量以 Console validate 为准（#234）

- 状态：待合入
- 日期：2026-11-30
- 相关：issue #234、#230（Console client）、#232（org 级套餐）、
  `crates/roostbot-billing`、`crates/roostbot-api/src/routes/billing.rs`、
  `crates/roostbot-api/src/tier.rs`

## 结论

`GET /api/v1/billing/roost` 不再把用户 Bearer 转发到 Console 的同名路径
（Console 没有这个路径）。改为用服务 HMAC + `X-User-Id` 调
`POST /api/auth/validate`（`check_quota=chat`），把
`plan_display_name` / `access_tier` / `quota.*` 映射成前端 `PlanPanel` 的形状。

模型锁定与 `users.plan_tier` / `access_tier` 回显也读 Console 的
`access_tier`；本地 `users.plan_tier` 降级为 fallback / 缓存。tier 在进程内按
用户缓存 60 秒，避免每次模型列表都打 Console。

未配置 Console → `200 {enabled:false, available:false}`；配置了但不可达 →
`200 {enabled:true, available:false}`；Console 明确的 4xx/5xx（含 429）原样
透传状态码、`Retry-After` 与响应体。

## 关键取舍

### 1. "不可用"不是"余额为零"

禁用 / 不可达时字段是 `null`，前端显示 `—` 与说明，不回 `0`。这区分了
"这个部署没有钱包"与"钱包真的空了"。

### 2. 本地 tier 只做缓存和降级

Console 是套餐唯一真相。本地表保留是为了在 Console 未配置、超时或返回体缺
`access_tier` 时仍能启动并限制模型；它不是第二套可独立修改的真相。

### 3. 不做 org 切换

当前按用户查询；Console 的钱包/套餐按 org 记账，真正的 org 切换、成员权限
属于 #232。本 ADR 只固定"读哪一条数据"。

## 代价

- 每个活跃用户最多每 60 秒多一次 Console validate 调用；Console 故障时
  模型门禁会暂时使用本地旧档（缓存/fallback），可能短暂与 Console 不一致。
- 部署需要新增 `ROOSTBOT_CONSOLE_SERVICE`（缺省 `roostbot`）与
  `ROOSTBOT_CONSOLE_SERVICE_SECRET`（base64，对应 Console `SERVICE_SECRETS`）；
  只配 base URL 不配密钥时计费返回 `available:false`。
- 429 原样透传给前端，前端必须按 `Retry-After` 退避（已有行为）。

## 何时重估

- #230 的 Console client（lease / usage / 统一重试）合入后，复用其传输层，
  删除本仓的最小 validate 调用。
- #232 引入 org 上下文后，把 validate 的 `X-User-Id` 换成/补上 org 维度。
- Console 若提供稳定的只读账单端点，可去掉 validate 里的 `check_quota` 副作用，
  改为纯读接口。

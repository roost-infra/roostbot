# ADR 0038：套餐选择/支付走 Console，roostbot 只做同源代理

- 状态：**已采纳（#235）**
- 日期：2026-11-30
- 关联：#232、#234、#235、ADR 0012

## 结论

部署层 nginx 把 `/console-api/` 同源反代到 `https://www.roostbots.com/console-api/`，
并透传用户的 `Authorization` 与 `Content-Type`。下单、轮询、支付二维码与支付回调
全部由 Console 处理；roostbot 不建订单表、没有回调端点、不参与定价。

`GET /api/v1/billing/roost` 改为调用 Console 的 validate 接口
（`/api/auth/validate`，#234），不再转发同名的 `/api/v1/billing/roost`。
用户 → 组织的 resolve（#232）在 Console 侧完成，未登录 / 无 org 的 401/403
原样返回，前端据此禁用购买。

## 代价

- 部署依赖 `www.roostbots.com` 的可用性与 DNS；Console 故障时套餐页无法下单
  （`GET /api/v1/billing/roost` 已有 502 `console_unavailable` 的明确失败）。
- 前端套餐卡片与 SKU 仍是常量，上线前必须与 Console 的产品/SKU 人工对齐。
- 支付成功后的权益刷新由 Console 驱动，roostbot 不监听回调，只在前端轮询到
  `fulfilled` 后重新读取 validate。

## 何时重估

- Console 提供稳定的公开定价/权益 API，前端可以去掉硬编码套餐常量时。
- 需要把订单/发票嵌进 roostbot 页面而不是跳转 Console 时。
- #232 的组织映射下沉到 roostbot，或 #234 的 validate 路径/字段发生变化时。

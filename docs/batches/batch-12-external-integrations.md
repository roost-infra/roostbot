# 批次 12：外部集成（除 claude-code）

> 状态：**未开始** ｜ 契约内路由 33 条：✅ 17 ／ ☐ 16 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 2（用户/密钥）+ 批次 5（工作区级配置）+ 批次 9a（features 开关）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把需要外部账号的集成做成"有配置就通、没配置就诚实 503"的控制面。范围：微信扫码绑定、OAuth（含 Claude 登录回调）、连接应用、财报日历、插件安装/启停/导出、市场、页面插件、内容台、计费查询。claude-code 的机器绑定不在本批（属批次 11）。

## 2. 数据模型

- `integration_accounts(user_id, provider, account_ref, ciphertext, fingerprint, status, created_at)`（微信 / OAuth / 连接应用共用）
- `plugins(id, user_id, workspace_id, name, version, manifest jsonb, enabled, installed_at)`
- `page_plugins(id, user_id, plugin_id, enabled, config jsonb)`
- `content_desk_state(user_id, payload jsonb)`（v1 单行 upsert）

## 3. 接口清单（33 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/billing/roost` | web/src/lib/roostBilling.ts:16 |
| ✅ | `GET` | `/api/v1/calendar/earnings` | web/src/pages/Dashboard/utils/api.ts:504 |
| ✅ | `GET` | `/api/v1/connected-apps` | web/src/pages/Apps/api.ts:36 |
| ✅ | `POST` | `/api/v1/connected-apps/{slug}/connect` | web/src/pages/Apps/api.ts:57 |
| ✅ | `DELETE` | `/api/v1/connected-apps/accounts/{account_id}` | web/src/pages/Apps/api.ts:65 |
| ✅ | `DELETE` | `/api/v1/connected-apps/key` | web/src/pages/Apps/api.ts:48 |
| ✅ | `PUT` | `/api/v1/connected-apps/key` | web/src/pages/Apps/api.ts:41 |
| ☐ | `POST` | `/api/v1/content-desk/ops` | web/src/pages/ContentDesk/ContentDesk.tsx:69 |
| ☐ | `GET` | `/api/v1/content-desk/state` | web/src/pages/ContentDesk/ContentDesk.tsx:59 |
| ☐ | `GET` | `/api/v1/marketplace` | web/src/pages/ChatAgent/utils/api/marketplace.ts:82 |
| ✅ | `DELETE` | `/api/v1/oauth/{key}` | web/src/api/oauth.ts:108 |
| ✅ | `POST` | `/api/v1/oauth/{key}/device/initiate` | web/src/api/oauth.ts:112 |
| ✅ | `POST` | `/api/v1/oauth/{key}/device/poll` | web/src/api/oauth.ts:124 |
| ✅ | `GET` | `/api/v1/oauth/{key}/status` | web/src/api/oauth.ts:103 |
| ✅ | `POST` | `/api/v1/oauth/claude/callback` | web/src/api/oauth.ts:152 |
| ✅ | `POST` | `/api/v1/oauth/claude/initiate` | web/src/api/oauth.ts:143 |
| ☐ | `GET` | `/api/v1/page-plugins` | web/src/plugins/api.ts:13 |
| ☐ | `PATCH` | `/api/v1/page-plugins/{plugin_id}` | web/src/plugins/api.ts:19 |
| ☐ | `GET` | `/api/v1/plugins` | web/src/pages/ChatAgent/utils/api/plugins.ts:186 |
| ☐ | `POST` | `/api/v1/plugins` | web/src/pages/ChatAgent/utils/api/plugins.ts:210 |
| ☐ | `DELETE` | `/api/v1/plugins/{name}` | web/src/pages/ChatAgent/utils/api/plugins.ts:299 |
| ☐ | `GET` | `/api/v1/plugins/{name}` | web/src/pages/ChatAgent/utils/api/plugins.ts:192 |
| ☐ | `PATCH` | `/api/v1/plugins/{name}/enabled` | web/src/pages/ChatAgent/utils/api/plugins.ts:276 |
| ☐ | `GET` | `/api/v1/plugins/{name}/export` | web/src/pages/ChatAgent/utils/api/plugins.ts:310 |
| ☐ | `POST` | `/api/v1/plugins/{name}/sse-upgrades` | web/src/pages/ChatAgent/utils/api/plugins.ts:288 |
| ☐ | `POST` | `/api/v1/plugins/{name}/update` | web/src/pages/ChatAgent/utils/api/plugins.ts:251 |
| ☐ | `POST` | `/api/v1/plugins/{name}/update/upload` | web/src/pages/ChatAgent/utils/api/plugins.ts:267 |
| ☐ | `POST` | `/api/v1/plugins/upload` | web/src/pages/ChatAgent/utils/api/plugins.ts:229 |
| ✅ | `GET` | `/api/v1/wechat/qr-status` | web/src/pages/Settings/panels/WeChatTab.tsx:85 |
| ✅ | `GET` | `/api/v1/wechat/qrcode` | web/src/pages/Settings/panels/WeChatTab.tsx:76 |
| ✅ | `GET` | `/api/v1/wechat/recent` | web/src/pages/Settings/panels/WeChatTab.tsx:55 |
| ✅ | `GET` | `/api/v1/wechat/status` | web/src/pages/Settings/panels/WeChatTab.tsx:43 |
| ✅ | `POST` | `/api/v1/wechat/unbind` | web/src/pages/Settings/panels/WeChatTab.tsx:130 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- **没配置就 503 `integration_unconfigured`，绝不返回假成功或空数组**；上游地址与凭据全部来自配置（`ROOSTBOT_<PROVIDER>_BASE_URL` / `_CLIENT_ID` / `_SECRET`）。
- 外部凭据与 `user_api_keys` 同级：密文 + 指纹，永不回显；响应只给 `account_ref` 与状态。
- 所有 webhook / callback **必须验签**；没有验签或验签失败一律 401（含 `oauth/*/callback`）。
- 第三方调用要有超时与退避；429 按 `Retry-After` 冷却，窗口内不再打上游（照批次 8a 的做法）。
- `billing/*` 只转发 `roost-console`（`ROOSTBOT_CONSOLE_BASE_URL`），**不建计费表**。
- 插件的 `manifest` 需要严格 schema（name/version/tools[]），非法清单 400 `invalid_manifest`；插件工具只有 `enabled` 时才进 ToolSurface。
- `plugins/{name}/sse-upgrades` 是流式升级日志：未实现时返回 501，不要伪造进度。

## 5. 验收标准（可执行）

- 未配置微信 → GET /wechat/status 返回 configured=false，POST /wechat/qrcode 503
- OAuth callback 缺签名 → 401；签名正确但 state 不匹配 → 400 `invalid_state`
- 连接应用列表不含任何密文/凭据；删除账号后列表少一条
- 插件上传非法 manifest → 400 invalid_manifest；合法 → 201 且 GET 列表可见
- 插件 enabled=false 时其工具不出现在 ToolSurface
- GET /billing/roost 在未配 console 时 503；配了则转发并原样返回
- 所有集成路由在 `features` 里按配置反映可用性

## 6. 风险与已知取舍

- 微信扫码登录有真实账号依赖，测试只能靠假上游（扫码轮询状态机要单独测）。
- 插件工具进 ToolSurface 会扩大攻击面：manifest 里的命令/URL 必须过策略与审批。
- OAuth 的 device flow 与 callback 两条路径状态机不同，别混用。

## 7. 明确不做

- claude-code 的机器绑定与登录流程（批次 11）
- 真实第三方账号的联调
- 计费逻辑本体（roost-console）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

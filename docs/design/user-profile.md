# 用户资料字段：设计与契约同步（#237）

> 关联：issue #237、`docs/contracts/api-v1.md` §5.1、`docs/contracts/user-center.md` §1、
> `contract/fixtures/users-me.json`。路由与 DTO 的真相在
> `crates/roostbot-api/src/routes/users.rs`；本文记录**为什么这样存、三条写入口的语义
> 差异与校验边界**，供前端/接口调用方核对。

## 0. 结论先行

```
① email / timezone / locale / onboarding_completed / personalization_completed
   五个资料字段落 user_preferences.payload.other_preference，不加 users 列、不加迁移；
② PUT /users/me、POST /users、POST /auth/sync 共用同一个 ProfileBody 与同一个校验点：
   PUT /users/me 是部分更新，POST /users 是 ensure（200/201），
   POST /auth/sync 是"只补缺、不覆盖"；
③ GET /users/me 读同一份数据：显式值优先，缺省回退旧推导
   （dsalpha onboarding 标记 / has_api_key），存量用户不被重置。
```

## 1. 为什么落在 preferences，而不是 `users` 列

- 这五个字段没有唯一索引 / 外键 / 跨表 join 需求，`user_preferences.payload`
  本来就是应用设置与 onboarding 状态的既定归宿；
- 新增 `users` 列会让三条写入口与 #236（持仓 / 自选物化、派生计数）争迁移序号，
  而本批只是把已有偏好键提升为正式契约；
- 代价：`DELETE /users/me/preferences` 是"重置为默认值"，会一并清空这五个字段
  —— 与偏好语义一致，但需要调用方知道；将来 email 若要参与唯一约束或登录检索，
  再单独加列并回填（届时以 `users` 列优先，本设计重估）。

## 2. 写入口与 patch 语义

| 入口 | `display_name` / `avatar_url` | 其余五个字段 | 语义 |
|---|---|---|---|
| `PUT /v1/users/me` | 写 `users` 列 | 深合并进 `other_preference` | **部分更新**：省略 / `null` = 该字段不动；其余兄弟键保留 |
| `POST /v1/users` | 同上 | 同上 | **ensure**：已存在 200 / 新建 201 + `Content-Location: /api/v1/users/me`；请求体里带的字段照写 |
| `POST /v1/auth/sync` | 只在该列为空时写 | 只在 preferences 无值且无旧推导时写 | **补缺**：登录时只填缺失值，永不覆盖显式值 |

- 请求体是同一个 `ProfileBody`：`display_name`（`name` 是别名）/ `avatar_url` /
  `email` / `timezone` / `locale` / `onboarding_completed` / `personalization_completed`。
- `plan_tier` / `created_at` / `id` **不在 DTO 里**，传了被 serde 丢弃（敏感字段不接受的
  实现方式，不是 handler 逐个检查）。
- `display_name` / `avatar_url` 写 `users` 列；其余五个字段只写
  `user_preferences.payload.other_preference.<key>`，不写 `users` 表。

### 2.1 auth/sync 的"已有值"判定

| 字段 | 视为已有值（丢弃本次提供的值） |
|---|---|
| `display_name` / `avatar_url` | `users` 对应列非空 |
| `email` / `timezone` / `locale` | `other_preference.<key>`（顶层同名键兜底）非空 |
| `onboarding_completed` | 显式布尔已存，**或** dsalpha 旧 onboard 标记成立 |
| `personalization_completed` | 显式布尔已存 |

理由：auth 每次登录都会带浏览器探测的 `timezone` 与 auth 侧的 `email`
（`apps/web/src/contexts/AuthContext.tsx` 的 `POST /api/v1/auth/sync`），直接写会让
用户在 Settings 里的选择在下次登录被冲掉。

## 3. 校验（三条入口共用，失败 400）

| 字段 | 规则 | 400 `detail.message` |
|---|---|---|
| `display_name` | trim 后非空、≤ 100 字符 | `display_name 不能为空` / `display_name 最多 100 个字符` |
| `avatar_url` | ≤ 2048 字节、`http://` 或 `https://` | `avatar_url 过长` / `avatar_url 必须是 http(s) URL` |
| `email` | trim 后非空、≤ 254 字节；单 `@`；local ≤ 64、不能点号首尾或连续、只允许 ASCII 本地字符集；domain 至少含一个点，label 非空且不以 `-` 首尾 | `email 格式不合法` |
| `timezone` | `chrono_tz::Tz` 能解析（IANA 时区） | `timezone 必须是 IANA 时区（如 Asia/Shanghai）` |
| `locale` | `en` / `en-US` / `zh` / `zh-CN`（`en` / `zh` 兼容 `GET /users/me` 的历史默认值与存量数据） | `locale 必须是 en / en-US / zh / zh-CN 之一` |

- 错误体沿用全局形状 `{"detail": {"message": "..."}}`（`ApiError::BadRequest`，
  经 `roostbot-api/src/error/mod.rs` 出口）。
- 校验是**先出 patch 再落库**：任一字段非法 → 整次请求 400，已有资料一个字段都不改。
- `email` 只做边界校验，不追求完整 RFC 5322（不为此引入新依赖，也不会让投递更可靠）；
  auth/sync 拿到的邮箱同样过这里，避免上游脏值回显。

## 4. GET /users/me 的回显

- `email` / `timezone`：preferences 里的值，没有就是 `null`（诚实空值，不编造）；
- `locale`：preferences 里的值，没有就是 `"en"`；
- `onboarding_completed`：显式布尔 > dsalpha `other_preference.onboarding` 标记 > `false`；
- `personalization_completed`：显式布尔 > `has_api_key`（旧语义兼容：有自己的 key
  就算完成，避免存量用户被重置为未完成）；
- 响应形状契约是 `contract/fixtures/users-me.json`：**keys 不变**（`email` 一直都在
  required 里，只是可空），本批改的是这些键的**取值语义**。

## 5. 消费者（前端是契约）

| 字段 | 前端调用点 |
|---|---|
| `email` | `apps/web/src/types/api.ts` 的 `User`；`contexts/AuthContext.tsx` 登录时带 auth 邮箱 |
| `timezone` | 写：`pages/Settings/panels/GeneralPanel.tsx`；读：`hooks/useHomeTimezone.ts`、会话 system 的时区段（`conversation::sync_session_system`） |
| `locale` | 写：`hooks/useLocaleChoice.ts`、`pages/Settings/panels/GeneralPanel.tsx`；读：`hooks/useUser.ts` |
| `onboarding_completed` | 读：`pages/Onboarding/OnboardingProvider.tsx`、`pages/ChatAgent/components/ChatView.tsx`、`pages/Onboarding/welcome/useWelcomeOffer.ts`（该状态当前由 `other_preference.onboarding` 旧标记写入） |
| `personalization_completed` | 读：`pages/Onboarding/OnboardingProvider.tsx`、`pages/Dashboard/hooks/useOnboarding.ts` |
| `name` | 写：`pages/Settings/panels/AccountPanel.tsx` |
| `avatar_url` | 头像上传接口（`POST /users/me/avatar`）另管；`AccountPanel.tsx` 发起上传 |

## 6. 验证

- `apps/server/tests/users.rs`：部分更新不冲掉兄弟字段、非法 email/timezone/locale
  返回 400 且不写库、onboarding/personalization 显式值落库并优先于旧推导、
  auth/sync 补缺不覆盖。
- `apps/server/tests/shape_contract.rs`：`GET /users/me` 的空数据路径与派生字段仍满足
  `contract/fixtures/users-me.json`。

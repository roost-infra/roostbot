# 用户中心（进阶）接口形状（批次 2b）

> 状态：**已实现**（批次 2b）。本文只记录**响应形状与状态码**，不改
> `docs/contracts/api-v1.md`（那份是全局约定，改动要走 ADR）。
> 路由真相仍是 `crates/roostbot-api/src/routes/{users,user_center}.rs` 的 `ROUTES`。
>
> 迁移：`crates/roostbot-db/migrations/0022_user_center.sql` +
> `0093_push_devices.sql`（推送设备，issue #325）。
> 存储：`roostbot_store::UserCenterStore`（`Stores::user_center`）。

## 0. 通用

- 错误体沿用 `{"detail": "..."}`；语义明确的错误 `detail` 是对象且带 `code`。
- 时间 RFC 3339，毫秒，UTC（`...Z`）。
- 新建类接口回 `201` + `Content-Location`。
- 越权与不存在同形：**404**（`holding_not_found` / `watchlist_not_found` /
  `watchlist_item_not_found`）。

## 1. 身份自举

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/v1/users` | `{display_name?, avatar_url?, email?, timezone?, locale?, onboarding_completed?, personalization_completed?}`（`name` 是 `display_name` 别名） | `200`（已存在）/ `201`（新建）+ `Content-Location: /api/v1/users/me`，body = User |
| POST | `/api/v1/auth/sync` | 同上 | `200` User |

- `user_id` 只来自 JWT 的 `sub`（`Principal`）。请求体里的 `id` / `sub` /
  `plan_tier` / `created_at` **不在 DTO 里，传了也被忽略**。
- `plan_tier` 只由 `UserStore::set_plan_tier`（订阅 webhook / 运维）修改。
- `auth/sync` 幂等：两次调用只有一行，`created_at` 不变；资料字段**只补缺**，
  不覆盖用户通过 `PUT /users/me` 保存的显式值（auth 每次登录都会带浏览器
  探测的 timezone）。
- `email` / `timezone` / `locale` / `onboarding_completed` /
  `personalization_completed` 落在 `user_preferences.payload.other_preference`；
  `GET /users/me` 读同一份数据。显式的 onboarding/personalization 布尔值优先，
  缺省时兼容旧推导（dsalpha onboarding 标记 / `has_api_key`）。

User 对象（与批次 2 的 `GET /users/me` 一致）：

```jsonc
{
  "id": "...", "user_id": "...",       // user_id 是 id 的别名
  "display_name": null, "name": null,  // name 是 display_name 的别名
  "avatar_url": null, "plan_tier": 0, "access_tier": 0,
  "email": null, "timezone": null, "locale": "en",
  "has_api_key": false, "has_oauth_token": false,
  "onboarding_completed": false, "personalization_completed": false,
  "deployment_serves": false,
  "created_at": "...", "updated_at": "..."
}
```

形状真相是 `contract/fixtures/users-me.json`；各资料字段的存储、校验与
`auth/sync` 只补缺语义见 `docs/design/user-profile.md`。

## 2. 头像

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/v1/users/me/avatar` | `{content_base64, content_type}` | `200 {avatar_url, content_type, size_bytes}` |
| GET | `/api/v1/users/{user_id}/avatar` | — | 图片字节（`image/png` \| `image/jpeg`） |

- 只接受 `image/png` / `image/jpeg`（`; charset=...` 参数会被忽略），否则
  **415** `unsupported_media_type`；同时校验**文件头魔数**，声明与内容不符也是 415。
- 解码后 > 256 KiB → **413** `avatar_too_large`（`detail.max_bytes = 262144`）。
- 落盘：`<data_dir>/avatars/<user_id>.<png|jpg>`，原子写（临时文件 + rename）。
- `avatar_url` 是**相对 API 路径**：`/api/v1/users/<url-encoded user_id>/avatar`。
  **不含 `data_dir` / 宿主机路径**。前端直接用（同源）。
- `GET .../avatar` **不要求 Bearer**：浏览器 `<img src>` 不会带 `Authorization`。
  代价是头像公开可读（同 GitHub avatars），内容只是用户自己上传的图片。
- `users.avatar_path` 存相对 `data_dir` 的路径，`users.avatar_url` 存上面那条 URL。

## 3. 偏好

| 方法 | 路径 | 响应 |
|---|---|---|
| DELETE | `/api/v1/users/me/preferences` | `204` |

- 语义是**重置为默认值**（等价 `PUT {}`），不是删行。
- 之后 `GET` 返回 `{}`（与"新用户"同一形状）。

## 4. 持仓

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/api/v1/users/me/portfolio` | — | `{holdings: [Holding]}` |
| POST | `/api/v1/users/me/portfolio` | `{symbol, shares, cost_basis?, currency?}` | `201` Holding |
| PUT | `/api/v1/users/me/portfolio/{holding_id}` | 同字段，全部可选 | `200` Holding |
| DELETE | `/api/v1/users/me/portfolio/{holding_id}` | — | `204` |

```jsonc
{
  "id": "...", "symbol": "AAPL", "shares": 10.0, "cost_basis": 150.0,
  "currency": "USD",
  "market_value": null,     // 无行情 → null（不是 0，也不是 cost_basis）
  "unrealized_pnl": null,   // 同上
  "price_as_of": null,      // 估值来源的时间戳；null = 没有来源
  "created_at": "...", "updated_at": "..."
}
```

- **不做估值**：批次 8a 的行情接入前，`market_value` / `unrealized_pnl` 恒为 `null`。
  用成本价冒充市价会让"市值"永远等于成本 —— 数字看着合理但全错。
  前端拿到 `null` 显示 "—"。
- `symbol` 规范化：去空白 + 大写，允许 `[A-Za-z0-9._-]{1,32}`，否则
  **400** `invalid_symbol`。
- 同一用户同一 symbol 重复创建 → **409** `holding_exists`
  （`detail.symbol` 是规范化后的 symbol）。
- `shares ∈ (0, 1e12]`（400 `invalid_shares`）；`cost_basis ∈ [0, 1e12]`
  （400 `invalid_cost_basis`，缺省 0）；`currency` 三位字母（默认 `USD`）。

## 5. 自选股

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/api/v1/users/me/watchlists` | — | `{watchlists: [Watchlist]}` |
| POST | `/api/v1/users/me/watchlists` | `{name, position?}` | `201` Watchlist |
| PUT | `/api/v1/users/me/watchlists/{watchlist_id}` | `{name?, position?}` | `200` Watchlist |
| DELETE | `/api/v1/users/me/watchlists/{watchlist_id}` | — | `204` |
| GET | `/api/v1/users/me/watchlists/{watchlist_id}/items` | — | `{items: [Item]}` |
| POST | `/api/v1/users/me/watchlists/{watchlist_id}/items` | `{symbol, note?, position?}`（`notes` 是别名） | `201` 新建 / **`200` 已存在** |
| PUT | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | `{note?, position?}`（`notes` 是别名） | `200` Item |
| DELETE | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | — | `204` |

`{watchlist_id}` 除真实 UUID 外还接受逻辑 id **`default`**：解析成该用户的
第一条自选（`position` → `created_at` → `id`，与前端取 `listWatchlists()[0]`
的顺序一致）。**读** `default` 且一条自选都没有 → `200 {items: []}`（不建行）；
**写** `default` 且没有自选 → 懒创建一条名为 `Default` 的自选。响应里的
`watchlist_id` 与 `Content-Location` 都用解析后的真实 UUID。

```jsonc
// Watchlist
{ "id": "...", "name": "关注", "position": 0, "created_at": "..." }
// Item（`watchlist_item_id` 是前端认行的键；`id` 保留给旧消费方，两者同值）
{ "watchlist_item_id": "...", "id": "...", "watchlist_id": "...", "symbol": "AAPL",
  "position": 0, "note": "长期", "created_at": "..." }
```

- **重复添加是幂等 200**（`unique (watchlist_id, symbol)`）：返回已存在的那一条，
  不覆盖 `note` / `position`，列表仍只有一条。不是 409。
- 排序：`position` 升序 → `created_at` → `id`。
- `PUT .../items/{id}` 的 `note`：省略 = 不改，`null` = 清空，字符串 = 写入。
- 删除 watchlist 连带删除其 items（`on delete cascade`）。
- `name` 1–100 字符（400 `invalid_watchlist_name`）；`note` ≤500（400 `invalid_note`）。

## 6. 变更流

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/api/v1/users/me/thread-events` | `?after=<id>&limit=`（默认 50，上限 200） | `{events: [Event], next_after}` |

```jsonc
{
  "events": [
    { "id": 42, "thread_id": "...", "kind": "thread_created",
      "payload": {"workspace_id": "..."}, "created_at": "..." },
    { "id": 43, "thread_id": "...", "kind": "turn_finished",
      "payload": {"run_id": "...", "turn_id": "...", "status": "completed"},
      "created_at": "..." }
  ],
  "next_after": 43   // 空页时是 null
}
```

- `kind ∈ thread_created | turn_finished | thread_archived`。
  本批写入点：`turn::start_turn`（线程创建，仅首次）、`conversation::spawn_run`
  （回合结束，含房间 / 私信回合）。`thread_archived` 的写入点随归档路由（批次 3）。
- `?after=` 是**自增 id 的开区间**（`id > after`），不是 base64 cursor。
- 只返回本人的事件（`where user_id = $1`），越权不会漏数据。
- 写入是**尽力而为**：feed 不是真相（真相是 items，ADR 0003），写失败只记日志，
  不影响回合。

## 7. 推送设备（issue #325）

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/api/v1/users/me/push-devices` | — | `{devices: [PushDevice]}` |
| POST | `/api/v1/users/me/push-devices` | `{token, platform?, device_name?, app_version?}`（`device_token` 是别名） | `201` 新建 / **`200` 已存在** PushDevice + `Content-Location` |
| DELETE | `/api/v1/users/me/push-devices/{device_id}` | — | `204`；越权 / 不存在 **404** `push_device_not_found` |

```jsonc
// PushDevice：只有指纹，明文 token 与密文都不回显
{ "id": "...", "fingerprint": "sha256:0123456789abcdef",
  "platform": "ios", "device_name": "Alice 的 iPhone", "app_version": "1.2.3",
  "created_at": "...", "updated_at": "..." }
```

- `token` 去空白后 1–4096 字符、不能含空白，否则 **400**。
- 落库前经 `SecretBox` 封装（AES-256-GCM）；`token_sha256`（完整 64 hex）
  只用于幂等判重。`unique (user_id, token_sha256)` 保证同一用户同一 token
  只有一行：重复注册走 `on conflict do update`，返回原 `id` 与 `200`。
- 归属过滤在存储层（每个方法都带 `user_id`）；删除别人的 id 与不存在同形。

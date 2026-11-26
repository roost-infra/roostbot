# 批次 06：多智能体（bot / room / dm）

> 状态：**未开始** ｜ 契约内路由 26 条：✅ 26 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：依赖批次 3（线程）；引擎的子代理能力（ADR 0006）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把"一个人和一个 agent 对话"扩展成"多个 agent 在一个房间里协作"，以及 agent 之间的私信。

## 2. 数据模型

- `bots(id, user_id, name, role, runtime, model, created_at)`
- `rooms(id, owner_id, name, created_at)` + `room_members(room_id, bot_id)`
- `dm_threads / dm_contacts / dm_invites`

## 3. 接口清单（26 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/bots` | web/src/api/bots.ts:104 |
| ✅ | `POST` | `/api/v1/bots` | web/src/api/bots.ts:116 |
| ✅ | `DELETE` | `/api/v1/bots/{bot_id}` | web/src/api/bots.ts:126 |
| ✅ | `GET` | `/api/v1/bots/{bot_id}` | web/src/api/bots.ts:111 |
| ✅ | `PATCH` | `/api/v1/bots/{bot_id}` | web/src/api/bots.ts:121 |
| ✅ | `GET` | `/api/v1/bots/messages` | web/src/api/bots.ts:157 |
| ✅ | `GET` | `/api/v1/bots/messages/stream` | web/src/api/bots.ts:192 |
| ✅ | `GET` | `/api/v1/dm/contacts` | web/src/api/guestDm.ts:83 |
| ✅ | `POST` | `/api/v1/dm/contacts/{peer_bot_id}/block` | web/src/api/guestDm.ts:158 |
| ✅ | `POST` | `/api/v1/dm/contacts/{peer_bot_id}/send` | web/src/api/guestDm.ts:125 |
| ✅ | `GET` | `/api/v1/dm/invites` | web/src/api/guestDm.ts:108 |
| ✅ | `POST` | `/api/v1/dm/invites` | web/src/api/guestDm.ts:99 |
| ✅ | `DELETE` | `/api/v1/dm/invites/{invite_id}` | web/src/api/guestDm.ts:115 |
| ✅ | `GET` | `/api/v1/dm/requests` | web/src/api/guestDm.ts:90 |
| ✅ | `POST` | `/api/v1/dm/requests/{peer_bot_id}/accept` | web/src/api/guestDm.ts:136 |
| ✅ | `POST` | `/api/v1/dm/requests/{peer_bot_id}/decline` | web/src/api/guestDm.ts:147 |
| ✅ | `GET` | `/api/v1/dm/sent` | web/src/api/guestDm.ts:76 |
| ✅ | `GET` | `/api/v1/rooms` | web/src/api/rooms.ts:155 |
| ✅ | `POST` | `/api/v1/rooms` | web/src/api/rooms.ts:167 |
| ✅ | `GET` | `/api/v1/rooms/{room_id}` | web/src/api/rooms.ts:162 |
| ✅ | `PATCH` | `/api/v1/rooms/{room_id}` | web/src/api/rooms.ts:174 |
| ✅ | `GET` | `/api/v1/rooms/{room_id}/log` | web/src/api/rooms.ts:215 |
| ✅ | `POST` | `/api/v1/rooms/{room_id}/members` | web/src/api/rooms.ts:183 |
| ✅ | `DELETE` | `/api/v1/rooms/{room_id}/members/{bot_id}` | web/src/api/rooms.ts:194 |
| ✅ | `POST` | `/api/v1/rooms/{room_id}/messages` | web/src/api/rooms.ts:202 |
| ✅ | `GET` | `/api/v1/rooms/{room_id}/stream` | web/src/api/rooms.ts:262 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- bot 是**持久身份**，线程是它的会话；不要用线程代替 bot。
- 房间消息走 thread/turn/item 协议，不另起一套事件流。
- dm 的每段对话是一条 thread，`parent_thread_id` 不用来表达 DM。
- 与 `subagents`（引擎内的临时子代理）区分开：bot 是用户可见的、持久的。

## 5. 验收标准（可执行）

- 建 bot → 建 room → 拉 bot 进 room → 发消息 → 成员能看到 item 流
- dm：邀请 → 接受 → 双向发消息；被拉黑后发送 403

## 6. 风险与已知取舍

- 房间并发回合的准入粒度（每房间还是每 bot）需要先定。

## 7. 明确不做

- 群公告/置顶
- bot 市场

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

# 制品（artifacts）：形状、版本、分享与评论

> 适用批次 4。取值自 dsalpha `src/server/app/artifacts/models.py`：
> `ArtifactResponse` 有 `code / url / shared / keep_updated / latest_seq / bound_thread_id /
> open_comments / unread / legacy_refused`，`ArtifactVersionResponse` 有 `seq / entry_path /
> origin(owner|keep_updated|legacy) / byte_len / published_at`。

---

## 1. 什么是制品

**工作区里的一个文件 + 分享码 + 版本快照 + 评论**。

不是新存储：内容仍在工作区磁盘上；制品是它的"可分享视图"。
版本快照在**发布时**复制到独立目录，所以工作区被清理、文件被改，已发布的版本不受影响。

```text
workspace/reports/光模块.md
        │  用户点"发布"
        ▼
artifact(id, code=ab12cd, path=reports/光模块.md, latest_seq=3)
        ├─ version 1/2/3   → <data>/artifacts/<id>/<seq>/
        ├─ comments        → 针对版本或路径
        └─ share link      → /public/artifacts/ab12cd
```

---

## 2. 数据模型

```sql
create table artifacts (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces (id) on delete cascade,
    path            text not null,
    name            text not null,
    title           text,
    label           text,
    code            text unique,              -- 分享码；未分享时为 null
    shared_at       timestamptz,
    keep_updated    boolean not null default true,  -- 后续改动自动出新版本
    latest_seq      integer not null default 0,
    bound_thread_id uuid references threads (id) on delete set null,
    -- 生成该制品的 agent 线程（issue #239 的 creator 目标）；null = 来源未知
    origin_thread_id uuid references threads (id) on delete set null,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index artifacts_by_workspace on artifacts (workspace_id, updated_at desc);
create index artifacts_by_thread on artifacts (bound_thread_id);
create index artifacts_by_origin_thread on artifacts (origin_thread_id);

create table artifact_versions (
    artifact_id uuid not null references artifacts (id) on delete cascade,
    seq         integer not null,
    entry_path  text not null,                -- 快照里的入口文件（目录制品时是 index）
    byte_len    bigint not null,
    sha256      text not null,
    origin      text not null check (origin in ('owner','keep_updated','legacy')),
    title       text,
    label       text,
    published_at timestamptz not null default now(),
    primary key (artifact_id, seq)
);

create table artifact_comments (
    id          uuid primary key,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    version_seq integer,                      -- null = 针对整体
    author      text not null,
    body        text not null,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    deleted_at  timestamptz
);

create table artifact_reads (
    user_id     text not null,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    last_read_at timestamptz not null default now(),
    primary key (user_id, artifact_id)
);
```

批次 4b（迁移 `0025_artifact_tail.sql`）新增四张表：

```sql
create table artifact_comment_messages (   -- 评论线程里的回复，seq 从 1 递增
    id uuid primary key,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    comment_id  uuid not null references artifact_comments (id) on delete cascade,
    seq         integer not null check (seq >= 1),
    author      text not null,
    body        text not null,
    created_at  timestamptz not null default now(),
    unique (comment_id, seq)
);

create table artifact_comment_reads (      -- 单条已读（与 artifact_reads 取并集）
    user_id    text not null,
    comment_id uuid not null references artifact_comments (id) on delete cascade,
    read_at    timestamptz not null default now(),
    primary key (user_id, comment_id)
);

create table artifact_left_out (           -- 某次发布的排除清单
    artifact_id uuid not null,
    version_seq integer not null,
    path        text not null,
    reason      text not null check (reason in ('agent_state', 'too_large', 'binary')),
    primary key (artifact_id, version_seq, path),
    foreign key (artifact_id, version_seq)
        references artifact_versions (artifact_id, seq) on delete cascade
);

create table artifact_grants (             -- 只读、带过期的访问码
    id          uuid primary key,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    user_id     text,                      -- null = 匿名
    code        text not null unique,
    permission  text not null default 'read' check (permission = 'read'),
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
create unique index artifact_grants_by_target
    on artifact_grants (artifact_id, coalesce(user_id, ''));
```

`code` 用 6–8 位 base32（去 `0/O/1/I/l`），**不可枚举**：从 `latest_seq` 猜不到别人。

---

## 3. v1 的 19 条

批次 4 的 12 条：

```
GET    /v1/artifacts/{artifact_id}
PATCH  /v1/artifacts/{artifact_id}               改 title/label/path
GET    /v1/artifacts/{artifact_id}/versions
PUT    /v1/artifacts/{artifact_id}/binding       绑到线程
DELETE /v1/artifacts/{artifact_id}/binding
POST   /v1/artifacts/{artifact_id}/publish       生成新版本 + 分享码
POST   /v1/artifacts/{artifact_id}/unshare
GET    /v1/artifacts/{artifact_id}/comments
POST   /v1/artifacts/{artifact_id}/comments
PATCH  /v1/artifacts/{artifact_id}/comments/{comment_id}
DELETE /v1/artifacts/{artifact_id}/comments/{comment_id}
POST   /v1/artifacts/{artifact_id}/comments/read 标记已读（更新 unread）
```

批次 4b 补齐的 7 条：

```
POST   /v1/artifacts/{artifact_id}/comments/{comment_id}/messages  评论线程里追加一条回复
POST   /v1/artifacts/{artifact_id}/comments/{comment_id}/read      标记该条评论已读
GET    /v1/artifacts/{artifact_id}/destinations                    可发布到的目标列表
POST   /v1/artifacts/{artifact_id}/grant                           发只读、带过期的访问码
POST   /v1/artifacts/{artifact_id}/left-out                        最近一次发布的排除清单
POST   /v1/artifacts/{artifact_id}/status                          构建/发布状态
GET    /v1/artifacts/threads/{thread_id}/queued-comments           线程待处理的未读评论
```

### 3.1 形状

- `CommentView` 新增 `messages: [{id, artifact_id, comment_id, seq, author, body, created_at}]`：
  根评论正文仍在 `body`，`messages` 只放回复（`seq` 从 1 递增）。
  `POST comments/{id}/messages` 返回**整条评论**（201 + `Content-Location`），只有评论作者能回复。
- `POST comments/{id}/read` → `{comment_id, unread}`；单条已读与批量已读的并集决定 `unread`（幂等）。
- `destinations` → 评论目标解析（issue #239）。请求 `?beside=<thread_id>` 是文件面板
  旁边那条对话；响应同时给前端形状与旧键：

  ```jsonc
  {
    "artifact_id": "…",
    // 旧契约键：候选用目标线程的去重列表；configured=false = 没有任何可用目标
    "configured": false,
    "destinations": [],
    // 前端 ArtifactDestinations
    "default": { "rule": "bound", "thread": null, "workspace_id": "…" },
    "bound":   null,   // 制品绑定的线程（可用时）
    "beside":  null,   // ?beside= 那条对话（可用时）
    "creator": null    // 生成该制品的 agent 线程（origin_thread_id，可用时）
  }
  ```

  `ArtifactThread` = `{thread_id, title, workspace_id, usable, home}`。"可用" = 属于
  调用方、未软删、且在该制品工作区或调用方 Home（`home = true` 表示后者）。
  不可用的线程不出现（null），不泄露别人的标题。

  默认目标解析顺序：有效 binding → `bound`；否则读
  `other_preference.artifact_comment_destination`：`creator`（creator 可用，否则
  退 `beside`）→ `beside`（beside 可用）→ `new`。`new` 的 `thread` 为 null，
  `workspace_id` 是新建位置（制品工作区）。没有 `?beside=` 时 beside 为空。
- `grant` → `{grant_id, artifact_id, user_id, code, permission: "read", expires_at, expires_in, created_at}`。
  请求体 `{user_id?, expires_in?, permission?}`：`expires_in` 默认 3600 秒（60 秒–30 天）；
  只允许 `read`，否则 400 `grant_read_only`；给了 `user_id` 但用户不存在 → 404 `user_not_found`；
  同一 `(artifact_id, 目标)` 重复授权幂等（200，返回第一次那把码）。
- `left-out` → `{artifact_id, version_seq, left_out: [{path, reason}]}`，`reason ∈
  agent_state | too_large | binary`，来自最近一次发布；没发布过时 `version_seq` 为 null、列表为空。
  发布时这些文件**不进快照**：`.agents/`、单文件 > 10 MiB、含 NUL 的二进制。
- `status` → `{state, version?, error?, updated_at}`，`state ∈ ready | building | failed`。
  v1 发布是同步的：有版本 = `ready`（`version` 是 `ArtifactVersionResponse`），
  没有版本 = `failed`（`error: "version_missing"`）；`building` 保留给将来的异步发布。
- `queued-comments` → `{comments: [QueuedCommentView], next_after}`，按创建时间升序；
  `QueuedCommentView` = `CommentView` + `workspace_id / artifact_path / artifact_name`。
  `?after=` 接收上一页的 `next_after`（RFC 3339 严格大于），`?limit=` 默认 20 / 上限 200。
  返回该线程排队中的评论（`delivery = queued`）：**显式排队**（评论自带
  `thread_id`，就是这个线程）不看已读；**老口径**（没写 `thread_id`、制品绑在
  这个线程上）只返回当前用户未读的（迁移前的语义）。见 §3.2；线程不存在或
  不属于调用方一律 404。

---

### 3.2 评论锚点（issue #198，迁移 `0050_artifact_comment_anchor.sql`）

一条评论可以钉在文件里的某个位置。锚点的形状是前端
`apps/web/src/types/artifacts.ts` 的 `ArtifactCommentAnchor`（dsalpha PR #91），
后端在 `roostbot_store::CommentAnchor` 里逐字段定义并 `deny_unknown_fields`：
**别的 kind 的字段出现就是错误**，不静默忽略（`lines` 落进 `element` 会让 pin
指到别的地方）。

```jsonc
{ "kind": "element", "path": "div#root > p:nth-child(2)", "label": "第三段",
  "quote": "这一段要改", "prefix": "前面的话", "suffix": "后面的话",
  "detail": "高亮：这一段要改", "point": { "x": 0.25, "y": 0.75 } }
{ "kind": "text",   "quote": "选中的文字", "lines": "14-15" }      // 或 "page": 3
{ "kind": "named",  "label": "光模块出货量", "quote": "图 3" }
{ "kind": "area",   "elements": [{ "lines": "7" }, { "path": "p:nth-child(4)" }],
  "count": 4, "rect": { "x": 0.05, "y": 0.1, "w": 0.9, "h": 0.3 } }
{ "kind": "block",  "lines": "14-15", "label": "需求", "quote": "光模块需求翻倍" }
{ "kind": "cells",  "sheet": "Model", "ranges": [{ "range": "D3:D6", "values": "…" }] }
{ "kind": "region", "label": "出货量图", "boxes": [{ "page": 2, "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4 }] }
```

`CommentView` 因此多四个键（老行 `anchor` 为 `null`）：

| 键 | 说明 |
|---|---|
| `anchor` | 上面那个 JSON，**原样**回（服务端不重写、不补字段）；`null` = 没有位置 |
| `delivery` | `note`（留在文件）/ `queued`（等下一次 send）/ `sent`（已带进对话） |
| `thread_id` | 排队的目标线程，只有 `queued` 时非空 |
| `file_sha256` / `title` | 评论时那版文件的内容地址与标题（前端原样上传） |

**校验边界**（与前端 `pageProtocol.ts` 的 `ANCHOR_LIMITS` 逐项对齐，失败一律
400 `{code: "invalid_anchor", reason: "…"}`，`reason` 指出是哪个字段）：

| 规则 | 上限 / 条件 |
|---|---|
| 文本长度 | `path` ≤ 1000、`label`/`sheet` ≤ 300、`quote`/`values` ≤ 2000、`prefix`/`suffix` ≤ 200、`detail` ≤ 1000（**字符**数） |
| kind 必填 | `element` 需 `path` 或 `quote`；`text` 需 `quote`；`block` 需 `lines`；`cells` 需非空 `ranges`；`region` 需非空 `boxes`；`area` 需 ≥ 2 个 `elements` 且 `count` 在 2..=500 之间、`count ≥ elements.length` |
| 列表上限 | `ranges` / `boxes` / `elements` 各 ≤ 64 |
| 几何 | `point`/`rect`/`box` 的坐标是 0..=1 的分数；`box` 的 `x+w` / `y+h` ≤ 1.001（四舍五入余量）；点 = 两条边都为 0 的框 |
| 页 | `page` 1..=100000；一个 `region` 里的框**全带页或全不带页**（PDF vs 图片） |
| 行号 | `"7"` 或 `"14-15"`，1 起、跨度向前 |
| 单元格 | `"D3"` 或 `"D3:D6"`，列 1–3 个字母、行 1 起、跨度向前 |

**投递**：`POST /comments` 的 `delivery` 缺省是 `queued`（迁移前的评论也是这个口径：
未读即在队列里），`note` 表示留在文件上；`delivery = queued` 可以给 `thread_id`
把评论排到**指定线程**（不给就用"绑定了这个线程的制品"这一旧口径）。
**省略 `delivery` 与 `thread_id` 两个字段**时按 destinations 的默认目标落库
（issue #239）：binding 可用就排到 binding，偏好 `creator` 时排到生成该制品的
线程（`artifacts.origin_thread_id`），否则仍是旧口径（不写线程）。显式给任一个
就按显式解析——单条评论覆盖默认目标。
`PATCH /comments/{id}` 与 `POST /comments/{id}/messages` 也接受
`delivery` + `thread_id`（前端"留在文件上"就是 PATCH `{delivery: "note"}`）。
客户端不能给 `delivery = sent`（400 `invalid_delivery`）：那是服务端注入后置的状态。

**立即发送**（前端 Enter 设置 = `send`）：`POST /threads/{id}/messages` 接受
`artifact_comment_ids`（≤50 条、去重后 UUID）与 `reading`（`chat` / `file`，
给了名单就必须给）。空闲回合在起跑时**点名领取**这批评论（作者必须是调用方，
`queued` / `note` 都收），置 `sent` + 已读后与排队评论同一落点注入本轮；`reading`
作为一句阅读位置提示进 `[File comments]` 块。线程在跑时收件箱只存文本，带评论的
send 直接 409 `comments_unavailable`（不静默丢）。`reading = file` 的"完整回答留在
评论下"需要 agent 侧回写评论线程，尚未实现（当前只影响对话里的回答口吻）。

**队列进 chat**：线程下一次 `POST /threads/{id}/messages`（真正的用户消息，不含
续跑/重试）会领走该线程排队中的评论——一次最多 50 条——在**本轮历史尾部**追加一条
临时消息交给模型，并把它们置成 `sent` + 该用户已读（一个存储动作里完成，并发两次
send 不会重复带）。临时消息不是 system（不动前缀缓存）、不落 items（下一轮历史里
没有它），开头是 `[File comments]`（已进 `prefix_diag::EPHEMERAL_MARKERS`）。
每题带 `comment_id`、文件路径、锚点的 `label`/`quote` 与位置（行/页/单元格/框）、
以及用户原话；原话截 500 字符、锚点引用截 200 字符。

`GET /artifacts/threads/{thread_id}/queued-comments` 与起跑时的领取用**同一个口径**
（`delivery = queued`），所以前端队列里看到的，就是下一次 send 带走的。口径分两支：

- **显式排队**：评论自带 `thread_id`（就是这个线程）——只看 `delivery`，**不看已读**。
  已读是"人看过了"，与"要不要送给 agent"是两件事；否则把一条已投递的评论 PATCH
  回 `queued` 会因为它已有已读记录而永远送不出去。
- **老口径**：没写 `thread_id`、制品绑定在这个线程上——保留"未读即在队列里"
  （迁移前的评论只有这个语义）。

领取时**路径与追问一起返回**：`{comment_id, path, label, quote, 位置, 评论人,
原话, 追问…}` 一次取全，不再二次查询（否则"已经置 `sent`、却查不到路径/追问"
会让评论被静默吞掉，或让模型只看到已经被追问撤销的旧要求）。

---

## 4. 版本语义（最容易做错的地方）

| 情况 | `origin` | 说明 |
|---|---|---|
| 用户点发布 | `owner` | 明确动作，一定出新版本 |
| `keep_updated=true` 且文件变了 | `keep_updated` | 自动出新版本，**必须有节流**（同一 artifact 60s 内最多一次） |
| 历史遗留数据迁移 | `legacy` | 只有迁移脚本会产生 |

三条规则：

1. **发布是快照，不是引用**：`publish` 时把文件复制进 `<data>/artifacts/<id>/<seq>/`，
   记录 `sha256` 与 `byte_len`。之后工作区怎么改都不影响已发布版本。
2. **内容没变就不出新版本**：`sha256` 相同直接返回现有 `latest_seq`（幂等）。
3. **目录制品**：`path` 指向目录时，`entry_path` 指向入口文件（`index.md` / `index.html`），
   其余文件一起快照；单制品文件数上限 200、总量上限 50 MiB，超限拒绝并给出明确原因
   （dsalpha 的 `legacy_refused: too_many_files | too_many_bytes` 就是这个）。

---

## 5. 与 agent/审批的关系

**制品是 agent 的产品，不是危险动作。**

| 动作 | 要不要审批 |
|---|---|
| agent 往工作区写文件（含 `artifacts/` 目录） | 按工作区 `access` 与工具策略（`write_file` 现有规则） |
| **发布**（生成分享码） | **不要**——但只有线程所有者能发布 |
| 未分享的制品被陌生人访问 | 404（不泄露存在性） |

新增一个工具 `publish_artifact {path, name, title?}`：agent 产出文件后调用它，
引擎据此发 `ItemKind::Artifact` 事件（前端侧栏立刻出现卡片）。
**不要**让 agent 直接调 `POST /artifacts/.../publish`——那需要用户会话，agent 只有 workspace token。

---

## 6. 协议改动

`ItemKind` 新增：

```rust
Artifact {
    artifact_id: Uuid,
    path: String,
    name: String,
    title: Option<String>,
    seq: u32,
},
```

加类型是兼容变更（旧前端忽略未知类型）。`roostbot-wire` 在 `AgentEvent::ArtifactProduced` 时发
`item_started` + `item_completed`（制品没有流式过程）。

---

## 7. 待定（批次 4 的验收问题）

1. **分享码能否撤销后重建**：`unshare` 后 `code` 置空；再次 `publish` 生成新码还是复用旧码？
   （倾向：生成新码——旧链接已经被发出去了，复用会让"撤销"变成假的。）
2. **评论是否通知作者**：依赖通知基础设施，v1 只体现在 `unread` 计数上。
3. **公开访问是否需要限流**：`/public/artifacts/{code}` 是匿名入口，建议按 IP 限流（批次 4 一起做或延后）。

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
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index artifacts_by_workspace on artifacts (workspace_id, updated_at desc);
create index artifacts_by_thread on artifacts (bound_thread_id);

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
- `destinations` → `{artifact_id, configured: false, destinations: []}`：v1 没有外部目标（批次 9 才有分发），
  **不编造**目标；`configured` 让前端区分"没有目标"与"还没配置"。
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
  只返回"绑定了该线程的制品"上当前用户未读的评论；线程不存在或不属于调用方一律 404。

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

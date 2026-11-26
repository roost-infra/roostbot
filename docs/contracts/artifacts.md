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

`code` 用 6–8 位 base32（去 `0/O/1/I/l`），**不可枚举**：从 `latest_seq` 猜不到别人。

---

## 3. v1 的 12 条（19 条里砍 7 条）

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

**不做**：`destinations`、`grant`、`left-out`、`status`、`queued-comments`（分发与外部集成）、
`comments/{id}/messages`（评论线程化）、`comments/{id}/read`（单条已读，用批量已读代替）。

理由：分发（发到微信/邮件/Notion）依赖外部集成，属于批次 9；
评论线程化在 v1 只是"回复"的排版问题，先做平铺。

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

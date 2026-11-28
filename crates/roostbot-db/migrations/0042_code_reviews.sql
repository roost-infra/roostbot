-- Git review：一个 review 冻结 base/head 两个提交，评论锚在 diff 行上。
-- 语义见 docs/adr/0018-git-review.md。评论的根/回复/已读与报表评论同形，
-- 但独立建表，避免 artifact_id + version_seq 的语义混进来。
create table code_reviews (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces (id) on delete cascade,
    thread_id       uuid not null references threads (id) on delete cascade,
    bot_id          uuid references bots (id) on delete set null,
    repo_path       text not null default '.',
    base_ref        text not null,
    base_sha        text not null,
    head_sha        text not null,
    status          text not null default 'open'
                    check (status in ('open', 'sent', 'closed')),
    created_by      text not null,
    created_at      timestamptz not null default now(),
    sent_at         timestamptz,
    closed_at       timestamptz,
    unique (thread_id, base_sha, head_sha)
);
create index code_reviews_by_workspace on code_reviews (workspace_id, created_at desc);
create index code_reviews_by_thread on code_reviews (thread_id, created_at desc);

create table code_review_comments (
    id              uuid primary key,
    review_id       uuid not null references code_reviews (id) on delete cascade,
    path            text not null,
    side            text check (side in ('old', 'new')),
    line            integer check (line is null or line > 0),
    blob_sha        text,
    body            text not null,
    author          text not null,
    resolved_at     timestamptz,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index code_review_comments_by_review on code_review_comments (review_id, created_at);

create table code_review_comment_messages (
    id          uuid primary key,
    review_id   uuid not null references code_reviews (id) on delete cascade,
    comment_id  uuid not null references code_review_comments (id) on delete cascade,
    seq         integer not null check (seq >= 1),
    author      text not null,
    body        text not null,
    created_at  timestamptz not null default now(),
    unique (comment_id, seq)
);
create index code_review_comment_messages_by_comment
    on code_review_comment_messages (comment_id, seq);

create table code_review_comment_reads (
    user_id     text not null,
    comment_id  uuid not null references code_review_comments (id) on delete cascade,
    read_at     timestamptz not null default now(),
    primary key (user_id, comment_id)
);

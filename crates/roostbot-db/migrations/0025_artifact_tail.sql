-- 制品收尾（批次 4b）：评论线程消息、单条已读、发布排除清单、只读授权。
--
-- 编号说明：0023（插件）与 0024（PTC）在其它分支占用，本分支直接取 0025；
-- sqlx 按版本号排序执行，编号不连续不影响。
--
-- 四条不变量（与 docs/contracts/artifacts.md 一致）：
--   1. 评论消息是**追加**的，`(comment_id, seq)` 唯一：同一评论里没有两条 seq 相同的消息；
--   2. 单条已读是 `(user_id, comment_id)` 上的一行，重复标记 = 覆盖时间，幂等；
--   3. 排除清单属于**某个版本的发布结果**，随 `artifact_versions` 级联删除；
--   4. 授权永远只读（check 约束把 `permission` 钉死成 `read`），且必须带过期：
--      `expires_at` 非空；同一 `(artifact_id, 用户)` 只允许一条——重复授权幂等。

create table artifact_comment_messages (
    id          uuid primary key,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    comment_id  uuid not null references artifact_comments (id) on delete cascade,
    -- 评论内的 1-based 序号，由插入语句在同一条 SQL 里分配（`max(seq) + 1`）。
    seq         integer not null check (seq >= 1),
    author      text not null,
    body        text not null,
    created_at  timestamptz not null default now(),
    unique (comment_id, seq)
);
create index artifact_comment_messages_by_comment
    on artifact_comment_messages (comment_id, seq);

create table artifact_comment_reads (
    user_id    text not null,
    comment_id uuid not null references artifact_comments (id) on delete cascade,
    read_at    timestamptz not null default now(),
    primary key (user_id, comment_id)
);

create table artifact_left_out (
    artifact_id uuid not null,
    version_seq integer not null,
    -- 相对制品目录（目录制品）的路径；文件制品永远为空。
    path        text not null,
    reason      text not null check (reason in ('agent_state', 'too_large', 'binary')),
    primary key (artifact_id, version_seq, path),
    foreign key (artifact_id, version_seq)
        references artifact_versions (artifact_id, seq) on delete cascade
);

create table artifact_grants (
    id          uuid primary key,
    artifact_id uuid not null references artifacts (id) on delete cascade,
    -- null = 匿名授权（只发码，不绑用户）。
    user_id     text,
    -- 只读分享码：与 artifacts.code 同一字符集，但**独立**于制品的分享状态，
    -- 所以 unshare 不会让已发出的授权码自动复活/失效。
    code        text not null unique,
    permission  text not null default 'read' check (permission = 'read'),
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
-- 同一制品对同一目标只授权一次；`coalesce` 让匿名（null）也参与唯一性。
create unique index artifact_grants_by_target
    on artifact_grants (artifact_id, coalesce(user_id, ''));
create index artifact_grants_by_artifact
    on artifact_grants (artifact_id, created_at desc);

-- 多智能体（批次 6）：bot / room / dm。
--
-- 三条边界（docs/batches/batch-06-multi-agent.md §4）：
--   1. **bot 是持久身份**，线程是它的会话：rooms / dm_threads 都只引用 threads.id，
--      不把 bot 本身塞进线程；线程被删时房问/DM 的映射一起删（on delete cascade）。
--   2. **房间消息走 thread/turn/item 协议**：rooms.thread_id 是房间唯一的会话线程，
--      消息正文只在 items 里；`room_rounds` 只补"这一轮是谁说的/由谁回答"这份
--      投影元数据（items 不携带 sender），不另存一份正文。
--   3. **dm 的每段对话是一条 thread**：dm_threads 把一对 bot 映射到一条线程；
--      `parent_thread_id` 不参与 DM（那是子代理关系）。
--
-- 并发不变量写在数据库里：
--   - 同一用户下 bot 名字唯一（部分唯一索引，软删后可复用名字）；
--   - 一对 bot 只能有一条 dm_thread（有序 pair，check 保证 a < b）；
--   - 一对 (bot, peer) 只能有一条联系人记录（唯一索引），状态迁移用 upsert/CAS。

create table bots (
    id          uuid primary key,
    user_id     text not null,
    name        text not null,
    role        text not null default 'analyst'
                check (role in ('analyst', 'chief_of_staff')),
    runtime     text not null default 'harness',
    model       text,
    -- 软删：行保留可审计，读接口一律过滤。名字部分唯一索引也因此能被复用。
    deleted_at  timestamptz,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);
create unique index bots_name_per_user on bots (user_id, name) where deleted_at is null;
create index bots_by_user on bots (user_id, created_at desc);

create table rooms (
    id          uuid primary key,
    owner_id    text not null,
    name        text not null,
    -- 房间的唯一会话线程。房间消息 = 这条线程的 turn/item，不另起事件流。
    thread_id   uuid not null unique references threads (id) on delete cascade,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);
create index rooms_by_owner on rooms (owner_id, updated_at desc);

create table room_members (
    room_id     uuid not null references rooms (id) on delete cascade,
    bot_id      uuid not null references bots (id) on delete cascade,
    added_at    timestamptz not null default now(),
    primary key (room_id, bot_id)
);
create index room_members_by_bot on room_members (bot_id);

-- 一轮房间消息的投影元数据：items 不携带 sender，日志接口靠这张表回答
-- "这条 user_message 是谁发的、这一轮由哪个 bot 回答"。
create table room_rounds (
    room_id     uuid not null references rooms (id) on delete cascade,
    round_id    uuid not null,              -- = turn_id
    user_id     text not null,              -- 发起这一轮的用户
    bot_id      uuid references bots (id) on delete set null,  -- 回答的成员 bot
    created_at  timestamptz not null default now(),
    primary key (room_id, round_id)
);

create table dm_threads (
    id          uuid primary key,
    thread_id   uuid not null unique references threads (id) on delete cascade,
    bot_a_id    uuid not null references bots (id) on delete cascade,
    bot_b_id    uuid not null references bots (id) on delete cascade,
    created_at  timestamptz not null default now(),
    check (bot_a_id < bot_b_id)
);
create unique index dm_threads_pair on dm_threads (bot_a_id, bot_b_id);

create table dm_invites (
    id          uuid primary key,
    bot_id      uuid not null references bots (id) on delete cascade,
    created_by  text not null,
    token       text not null unique,
    expires_at  timestamptz,
    max_uses    integer not null default 1 check (max_uses > 0),
    uses        integer not null default 0 check (uses >= 0),
    status      text not null default 'active'
                check (status in ('active', 'revoked', 'expired')),
    created_at  timestamptz not null default now()
);
create index dm_invites_by_bot on dm_invites (bot_id, created_at desc);

-- 联系人：每个方向一行（A→B 与 B→A 各一行），这样 GET /dm/contacts 与
-- /dm/requests 可以直接按 owner 过滤，不需要在应用层拼两个方向。
-- `initiated_by` 记录发起方 bot，用来区分"我发出的请求"与"待我接受的请求"。
create table dm_contacts (
    id              uuid primary key,
    owner_user_id   text not null,
    bot_id          uuid not null references bots (id) on delete cascade,
    peer_bot_id     uuid not null references bots (id) on delete cascade,
    status          text not null default 'pending'
                    check (status in ('pending', 'accepted', 'blocked')),
    invite_id       uuid references dm_invites (id) on delete set null,
    initiated_by    uuid not null,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now(),
    check (bot_id <> peer_bot_id)
);
create unique index dm_contacts_pair on dm_contacts (bot_id, peer_bot_id);
create index dm_contacts_by_owner on dm_contacts (owner_user_id, updated_at desc);

-- 投递账本：/dm/sent 与 /bots/messages 读它；正文同时作为 user_message 写进
-- dm_threads.thread_id，所以会话在既有 thread/turn/item 协议下可直接回放。
create table dm_messages (
    id              uuid primary key,
    thread_id       uuid not null references threads (id) on delete cascade,
    from_bot_id     uuid not null references bots (id) on delete cascade,
    to_bot_id       uuid not null references bots (id) on delete cascade,
    from_user_id    text not null,
    kind            text not null default 'message',
    content         text not null,
    status          text not null default 'delivered'
                    check (status in ('pending', 'delivered', 'failed', 'blocked')),
    created_at      timestamptz not null default now(),
    delivered_at    timestamptz
);
create index dm_messages_by_thread on dm_messages (thread_id, created_at);
create index dm_messages_by_from on dm_messages (from_bot_id, created_at desc);
create index dm_messages_by_to on dm_messages (to_bot_id, created_at desc);

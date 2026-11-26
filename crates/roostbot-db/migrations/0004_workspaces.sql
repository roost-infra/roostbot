-- 工作区：文件与配额的边界。
--
-- 为什么建表：工作区是"用户可见的资源"（名字、权限、状态），必须能被列出/改名/删除；
-- 但**文件不建表**——文件就在 root_path 下的真实目录里，列目录/读写都走
-- roostbot-tools 的 LocalFs（同一套路径校验），数据库只存边界。
--
-- root_path 由服务端决定（<data_dir>/workspaces/<id>），不接受客户端传：
-- 让客户端决定根目录等于让它决定要读写宿主机的哪个目录。
--
-- 并发不变量写在数据库里（ADR 0003）：
-- 每个用户最多一间名为 home 的工作区，用**部分唯一索引**表达。
-- 首次 GET /workspaces/home 的并发创建因此不需要应用层加锁：
-- 一条 `insert … on conflict (user_id) where name = 'home' do nothing` 即可。
--
-- status 先允许 starting/stopped/error（沙箱批次要用），当前实现恒为 ready；
-- api-v1.md 里写的 idle 不在其中——没有沙箱就没有"空闲运行态"，
-- 加了会变成永远不可能出现的枚举值。
create table workspaces (
    id          uuid primary key,
    user_id     text not null,
    name        text not null,
    description text,
    access      text not null default 'workspace_write'
                check (access in ('read_only','workspace_write','full')),
    root_path   text not null,
    status      text not null default 'ready'
                check (status in ('starting','ready','stopped','error')),
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);
create unique index workspaces_one_home_per_user on workspaces (user_id) where name = 'home';
create index workspaces_by_user on workspaces (user_id, updated_at desc);

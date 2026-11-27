-- bot 是持久身份，设置页要跟着它变：变更流多一种 kind。
--
-- `0022_user_center.sql` 把 `thread_events.kind` 的内联 check 写死成三种线程事件；
-- agent 用 `create_bot` 工具建了一个 bot 之后也要能刷新设置页，所以放开这一格。
-- `thread_id` 仍是「发生这一变化的会话」（必填外键，且删除线程时级联），
-- payload 带 `bot_id` / `name` / `role` / `workspace_id`。
--
-- 迁移号取 0038 而不是 0037：0037 留给 `docs/design/permissions.md` 的
-- `0037_permissions.sql`（另一批在做），两条迁移同时落地时版本号不能撞。
alter table thread_events drop constraint if exists thread_events_kind_check;
alter table thread_events add constraint thread_events_kind_check
    check (kind in ('thread_created', 'turn_finished', 'thread_archived', 'bot_created'));

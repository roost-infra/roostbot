-- issue #30：线程级可切换模型与调优字段。
--
-- 为什么只给 `pinned` 加列，其余三个（subagents_allowed / reasoning_effort /
-- fast_mode）放 `threads.settings` JSONB：
--   1. `pinned` 是**列表展示属性**，前端要按它排序/渲染，值不在线程语义里，
--      放在列上将来可以加部分索引（`where pinned`）而不必解析 JSONB；
--   2. 三个调优字段只是"下一回合读一次的偏好"，没有查询 / 索引需求；
--      `settings` 本来就是"只为下一回合保留事实"的容器（见 ThreadSettings），
--      与 `model` / `skills_hash` 同一生命周期，单开三列只会让每次读写都多碰
--      三列、迁移与回滚面变大。
--
-- `settings` 里的新键用 serde default + skip_serializing_if：老行的 JSONB 没有
-- 它们时读出来就是 `None`（跟随用户默认），不需要回填。
alter table threads add column if not exists pinned boolean not null default false;

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   alter table threads drop column if exists pinned;

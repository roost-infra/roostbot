-- 回合用量落库（上下文压缩 + 前缀缓存观测）。
--
-- 为什么放 runs 而不是单开表：用量是 run 的属性（一次执行花多少），
-- `GET /v1/runs/{id}` 已经按 run 查，加一列即可，不引入新的关联。
--
-- 为什么用 jsonb 而不是五列：`Usage` 的字段口径在 `roostbot-core` 里演进
-- （cache 读/写、estimated），宽表会让每次口径变化都改 schema；读路径只需要
-- 原样透出对象。缓存字段是前缀缓存是否命中的唯一证据，必须能查到。
alter table runs add column usage jsonb;

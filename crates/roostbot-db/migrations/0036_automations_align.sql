-- 自动化对齐 dsalpha（批次 07 / A 批）：数据模型 + 调度语义。
--
-- dsalpha 的 `automations` / `automation_executions` 是参照实现：
--   * 触发类型 cron / once / price（connector 明确不做）；
--   * cron 带 IANA 时区，`next_run_at` 由服务端按当地时钟换算成 UTC；
--   * 线程策略 new（每次新线程）/ continue（pin 一条线程）；
--   * 执行记录有 pending / waiting / running / completed / failed / timeout / skipped，
--     waiting 是"线程忙，排队等空"而不是失败；
--   * 熔断阈值按行（`max_failures`），停用时写 `disable_reason`。
--
-- 旧列 `cron` / `prompt` / `target_id` / `target_kind` / `delivery` **保留**：
-- 回填到新列，写入时两边同步，回滚到旧版本仍能读。没有 destructive rename。
--
-- 旧行回填口径：
--   * `cron_expression = cron`，`instruction = prompt`；
--   * `thread_strategy = 'continue'`（旧行为就是持续往 `target_id` 发，
--     不能悄悄改成 new），`conversation_thread_id = target_id`；
--   * `target_kind = 'bot'` 的旧行没有实现过，`bot_id = target_id` 但线程仍按
--     continue 走线程目标；
--   * 其余默认值：timezone=UTC、trigger_type=cron、max_failures=3。

-- ------------------------------------------------------------ automations 补列

alter table automations
    add column name                text,
    add column description         text,
    add column timezone            text not null default 'UTC',
    add column trigger_type        text not null default 'cron',
    add column cron_expression     text,
    add column trigger_config      jsonb,
    add column thread_strategy     text not null default 'new',
    add column conversation_thread_id uuid,
    add column bot_id              uuid,
    add column max_failures        integer not null default 3,
    add column disable_reason      text,
    add column delivery_config     jsonb,
    add column metadata            jsonb,
    add column last_run_at         timestamptz,
    add column instruction         text,
    -- 0011 时代没有这两列：执行落点与模型覆盖是前端 payload 的一部分。
    add column workspace_id        uuid,
    add column llm_model           text;

-- 回填（全部在一条迁移事务里，之后的写入由应用层两边同步）。
update automations
   set cron_expression = cron,
       instruction     = prompt,
       name            = coalesce(
           nullif(btrim(name), ''),
           '自动化 ' || left(replace(id::text, '-', ''), 8)
       ),
       last_run_at     = (
           select max(e.finished_at)
             from automation_executions e
            where e.automation_id = automations.id
       );

-- 旧行的工作区从它指向的线程回填（线程本来就带 workspace_id）；没有可回填的
-- 保持 NULL，执行时落到用户的 Home。
update automations a
   set workspace_id = t.workspace_id
  from threads t
 where a.workspace_id is null
   and a.target_kind = 'thread'
   and t.id = a.target_id;

-- 旧行为是持续会话：pin 回原来的目标线程。必须逐列写，不能只改策略——
-- 策略 continue 而没有 pin 时，第一次运行会新建线程并 pin，那会偏离旧行为。
update automations
   set thread_strategy        = 'continue',
       conversation_thread_id = case
           when target_kind = 'thread' then target_id
           else null
       end,
       bot_id = case
           when target_kind = 'bot' then target_id
           else bot_id
       end;

alter table automations
    alter column name set not null,
    alter column instruction set not null,
    add constraint automations_trigger_type_check
        check (trigger_type in ('cron', 'once', 'price')),
    add constraint automations_thread_strategy_check
        check (thread_strategy in ('new', 'continue')),
    add constraint automations_max_failures_check
        check (max_failures between 1 and 100);

-- 到期索引收窄到真正有排程的两种触发：price 由 B 批的价格监控接管，
-- 它没有 `next_run_at`，不该被调度器认领。
drop index if exists automations_due;
create index automations_due on automations (next_run_at)
    where enabled and next_run_at is not null
      and trigger_type in ('cron', 'once');

-- ------------------------------------------------------- automation_executions

alter table automation_executions
    add column skip_reason             text,
    add column failure_reason          text,
    add column delivery_result         jsonb,
    add column conversation_thread_id  uuid,
    add column started_at              timestamptz,
    add column dismissed_at            timestamptz,
    add column heartbeat_at            timestamptz;

-- 旧状态折叠到新词表：
--   fired     → running（回合已起跑；没有完成回调，历史行就停在 running）
--   dismissed → skipped + skip_reason=user + dismissed_at（"忽略"不再是状态）
update automation_executions
   set status      = 'running',
       started_at  = coalesce(started_at, created_at)
 where status = 'fired';
update automation_executions
   set status       = 'skipped',
       skip_reason  = coalesce(skip_reason, 'user'),
       dismissed_at = coalesce(dismissed_at, finished_at)
 where status = 'dismissed';

update automation_executions
   set heartbeat_at = coalesce(heartbeat_at, started_at, created_at)
 where status in ('pending', 'waiting', 'running');

alter table automation_executions
    drop constraint if exists automation_executions_status_check;
alter table automation_executions
    add constraint automation_executions_status_check
        check (status in ('pending', 'waiting', 'running', 'completed',
                          'failed', 'timeout', 'skipped'));

-- waiting 队列的"更早的 waiting"查询：同一条自动化按计划时间排序。
create index automation_executions_waiting
    on automation_executions (automation_id, scheduled_for, created_at)
    where status = 'waiting';
-- abandoned 清扫：心跳超时仍未结算的行。
create index automation_executions_unsettled
    on automation_executions (heartbeat_at)
    where status in ('pending', 'waiting', 'running');

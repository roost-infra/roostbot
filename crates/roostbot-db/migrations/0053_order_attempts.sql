-- issue #201：订单尝试账本（只读面）。
--
-- 一行是**一次下单授权**的最终状态：模型要下什么、用户批没批、券商回了什么。
-- 与前端 `web/src/types/orders.ts` / `utils/api/orders.ts` 的 `OrderAttempt`
-- 同形；金额与数量用 text 存（价格不是浮点数，见前端契约）。
--
-- 归属写进 `user_id`，读接口只按当前主体过滤——列表 / 详情都不接受"看别人"
-- 的参数（详情对其他用户回 403，不存在回 404，与前端 `useOrders` 的
-- `isDefinitiveOrderError` 一致）。
--
-- 分页是 keyset：`(created_at desc, attempt_id desc)`，游标是最后一行的
-- `attempt_id`。索引与排序完全对应，翻页不随写入漂移。
create table order_attempts (
    attempt_id               uuid primary key,
    user_id                  text not null,
    thread_id                uuid,
    workspace_id             uuid,
    conversation_response_id text,
    vendor                   text not null,
    server                   text,
    tool                     text,
    action                   text,
    mode                     text,
    account_ref              text,
    asset_class              text,
    -- 规范化后的订单（OrderSummary）；cancel / replace 等只带一小片，所以可空。
    "order"                  jsonb,
    status                   text not null,
    approval_required        boolean not null default false,
    decided_at               timestamptz,
    decision_message         text,
    executed_at              timestamptz,
    completed_at             timestamptz,
    vendor_order_id          text,
    -- 券商回报的成交数字，原样保留（decimal string）。
    filled_qty               text,
    avg_fill_price           text,
    fees                     jsonb,
    action_url               text,
    route                    jsonb,
    failure                  jsonb,
    parent_attempt_id        uuid,
    unlisted_at              timestamptz,
    created_at               timestamptz not null default now(),
    updated_at               timestamptz not null default now()
);

-- 列表的形状：`where user_id = $1 order by created_at desc, attempt_id desc`。
create index order_attempts_user_created
    on order_attempts (user_id, created_at desc, attempt_id desc);

-- 带状态过滤的同一页（status 是精确状态，前端把"状态组"展开成多个值）。
create index order_attempts_user_status_created
    on order_attempts (user_id, status, created_at desc, attempt_id desc);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists order_attempts;

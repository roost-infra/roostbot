-- position → 每线程无空洞的 seq。
--
-- 为什么改：全局 identity 会跨线程跳号，既不能当游标，也泄露其它线程的写入密度。
-- seq 在线程内单调、无空洞，直接用作 `?after=` 游标。
--
-- 并发：同一线程同时只允许一个 running 的 run（见 0001 的 runs_one_running_per_thread），
-- 所以「读 next_seq → +1 → 写回」在应用侧串行，不需要额外锁。

alter table threads add column next_seq bigint not null default 0;

-- 线程归属的工作区与线程级设置。workspace_id 暂时可空：
-- 建线程的接口（POST /threads）还没做，先允许遗留行为空。
alter table threads add column workspace_id uuid;
alter table threads add column settings jsonb not null default '{}'::jsonb;

alter table items drop column position;

alter table items add column seq bigint not null default 0;

-- 升级路径：如果这个库已经跑过 0002 且 items 非空，旧行的 seq 全是 0，
-- 直接建唯一索引会失败。先按 (created_at, item_id) 给每线程重排一次。
with ranked as (
    select thread_id, item_id,
           row_number() over (partition by thread_id order by created_at, item_id) as rn
    from items
)
update items i
   set seq = r.rn
  from ranked r
 where i.thread_id = r.thread_id and i.item_id = r.item_id;

-- 回填 threads.next_seq，保证新分配的序号接在历史之后。
update threads t
   set next_seq = coalesce(sub.max_seq, 0)
  from (select thread_id, max(seq) as max_seq from items group by thread_id) sub
 where t.id = sub.thread_id;

create unique index items_thread_seq on items (thread_id, seq);

drop sequence if exists items_position_seq;

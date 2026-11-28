-- issue #20：工作区文件备份清单（manifest + 内容寻址 blob）。
--
-- 为什么不复用 `0020_workspace_files.sql`：那份迁移是**上传**的元数据
-- （`file_uploads` / `file_grants` / `workspace_events`），与"备份了哪些文件"
-- 是两条生命周期。备份清单要让 `backup-status` 在 O(1) 内回答
-- "这个路径上次备份的 size/mtime/摘要是什么"，还要能被 prune 按工作区整批删；
-- 混进上传表只会让两边的索引都变大。编号仍按 issue 指定的 0045。
--
-- 每个用户文件一行，主键 `(workspace_id, path)`：
--   * `path` 是**相对工作区根**的路径，分隔符统一 `/`（Windows 也要可移植）；
--   * `mtime_ns` 存纳秒（i64）：状态分类靠 size + mtime，毫秒精度在
--     快速写入的测试里会漏掉变化；
--   * `sha256` 指向 `<data_dir>/blobs/<前两位>/<sha256>`，同摘要只存一份；
--   * `backed_up` = 这份内容是否已经落到 blob 存储。写 blob 失败时行会以
--     `backed_up = false` 落下（保住 size/mtime/sha 这份历史事实），下次
--     sync 会重试；`backup-status` 据此把它报成 `modified` 而不是 `backed_up`。
--
-- `workspace_backup_state` 是每工作区一行的状态：
--   * `last_backed_up_at`：最近一次**完整**扫描（无错误、prune 没被跳过）的时间；
--   * `restore_offered_at`：工作区目录在磁盘上整块不见了（且清单有行）时置位，
--     `POST .../files/restore-choice` 消费它（快照写回或保留空目录）；
--   * `restore_incomplete`：上次快照恢复有文件没写回去。为真时 sync **不 prune**
--     （"清单里有、目录里没有"是恢复失败，不是用户删除）；
--   * `scan_token` / `scan_expires_at`：每工作区同一时刻只允许一次扫描
--     （见 `claim_backup_scan`：租约而非会话锁，进程崩了 TTL 到了自动放行）。
--
-- 并发不变量（AGENTS.md 第 4 条）都写在 SQL 里：
--   * 清单写入是 `insert … on conflict (workspace_id, path) do update`；
--   * 扫描租约是 `on conflict … do update … where 租约为空 or 已过期`
--     ——只有一个请求能拿到 token；
--   * 恢复选择的消费是 `update … where restore_offered_at is not null`，
--     两个标签页同时点只有第一个成功。

create table workspace_files (
    workspace_id uuid not null references workspaces (id) on delete cascade,
    path         text not null check (length(path) > 0),
    size_bytes   bigint not null check (size_bytes >= 0),
    mtime_ns     bigint not null,
    sha256       text not null check (sha256 ~ '^[0-9a-f]{64}$'),
    backed_up    boolean not null default true,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (workspace_id, path)
);

-- 状态路由按工作区整表取（清单很小，一次全读比逐路径查快）。
create index workspace_files_by_workspace on workspace_files (workspace_id);
-- 待重试的行（blob 写失败 / 恢复没写回）单独走部分索引，扫描时不必翻全表。
create index workspace_files_pending on workspace_files (workspace_id)
    where not backed_up;

create table workspace_backup_state (
    workspace_id        uuid primary key references workspaces (id) on delete cascade,
    last_backed_up_at   timestamptz,
    restore_offered_at  timestamptz,
    restore_incomplete  boolean not null default false,
    scan_token          text,
    -- 租约到期时间：TTL 由**拿租约的人**在 claim 时决定，不能用后来者的 TTL 判。
    scan_expires_at     timestamptz,
    updated_at          timestamptz not null default now()
);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists workspace_backup_state;
--   drop table if exists workspace_files;

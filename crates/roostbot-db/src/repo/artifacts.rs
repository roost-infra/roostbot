//! 制品仓储。
//!
//! 并发原语（ADR 0003：不变量写在数据库里）：
//! - 版本号由 `artifacts.latest_seq` 串行分配：`select … for update` 锁住制品行，
//!   再插入 `(artifact_id, seq)`；`seq != latest_seq + 1` 一律拒绝，不覆盖旧快照。
//! - 分享码是 `artifacts.code` 上的唯一约束；冲突由数据库拒绝。
//! - 评论是软删（`deleted_at`），列表只取 `deleted_at is null`。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `artifacts` 行。时间戳是 `::text`，与 `ThreadRepo` 的约定一致。
#[derive(Debug, Clone, FromRow)]
pub struct ArtifactRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub name: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub code: Option<String>,
    pub shared_at: Option<String>,
    pub keep_updated: bool,
    pub latest_seq: i32,
    pub bound_thread_id: Option<Uuid>,
    /// 生成该制品的 agent 线程（迁移 `0090_artifact_origin_thread.sql`）。
    pub origin_thread_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewArtifactRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub name: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub keep_updated: bool,
    pub origin_thread_id: Option<Uuid>,
}

/// `PATCH` 的三字段：`None` = 不改；`Some(None)` = 置空。
#[derive(Debug, Clone, Default)]
pub struct ArtifactUpdateRow {
    pub title: Option<Option<String>>,
    pub label: Option<Option<String>>,
    pub keep_updated: Option<bool>,
}

#[derive(Debug, Clone, FromRow)]
pub struct VersionRow {
    pub artifact_id: Uuid,
    pub seq: i32,
    pub entry_path: String,
    pub byte_len: i64,
    pub sha256: String,
    pub origin: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub published_at: String,
}

#[derive(Debug, Clone)]
pub struct NewVersionRow {
    pub artifact_id: Uuid,
    pub seq: i32,
    pub entry_path: String,
    pub byte_len: i64,
    pub sha256: String,
    pub origin: String,
    pub title: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct CommentRow {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    /// 评论锚点（issue #198）：校验/解释留给 `roostbot-store` 的 `CommentAnchor`，
    /// 仓储这一层只透传 jsonb（同 `bots.rs` 的 `skills` 等列）。
    pub anchor: Option<serde_json::Value>,
    pub delivery: String,
    pub thread_id: Option<Uuid>,
    pub file_sha256: Option<String>,
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

/// 一条被领走的排队评论 + 它所在制品的路径。
///
/// 路径在**同一条语句**里 join 出来：如果先置 `sent` 再单独查路径，那一步的
/// 临时故障会让评论已经被消费、却没有进模型上下文。
#[derive(Debug, Clone, FromRow)]
pub struct QueuedCommentRow {
    #[sqlx(flatten)]
    pub comment: CommentRow,
    pub artifact_path: String,
    /// 评论线程里的追问（`seq` 升序的正文）。**领取时就取**，否则"已经置 sent、
    /// 再单独查追问失败"会让模型只看到被撤销的旧要求。
    pub replies: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct NewCommentRow {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    pub anchor: Option<serde_json::Value>,
    pub delivery: String,
    pub thread_id: Option<Uuid>,
    pub file_sha256: Option<String>,
    pub title: Option<String>,
}

/// 追加版本的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    Applied,
    /// 制品不存在（可能刚被删）。
    Missing,
    /// `seq` 不是下一个版本号（并发发布），调用方应重新读取后重试或回 409。
    NotNext,
}

/// 评论线程里的一条消息（批次 4b）。
#[derive(Debug, Clone, FromRow)]
pub struct CommentMessageRow {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub comment_id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// 发布时的排除项（批次 4b）。
#[derive(Debug, Clone, FromRow)]
pub struct LeftOutRow {
    pub path: String,
    pub reason: String,
}

/// 只读、带过期的授权（批次 4b）。
#[derive(Debug, Clone, FromRow)]
pub struct GrantRow {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub user_id: Option<String>,
    pub code: String,
    pub permission: String,
    pub expires_at: String,
    pub created_at: String,
}

const ARTIFACT_COLUMNS: &str = "id, workspace_id, path, name, title, label, code, \
     shared_at::text as shared_at, keep_updated, latest_seq, bound_thread_id, \
     origin_thread_id, created_at::text as created_at, updated_at::text as updated_at";

const VERSION_COLUMNS: &str = "artifact_id, seq, entry_path, byte_len, sha256, origin, title, label, published_at::text as published_at";

const COMMENT_COLUMNS: &str = "id, artifact_id, version_seq, author, body, anchor, \
     delivery, thread_id, file_sha256, title, \
     created_at::text as created_at, updated_at::text as updated_at, deleted_at::text as deleted_at";

/// `queued_comments` / `deliver_queued_comments` 共用的一份列（带 `c.` 前缀，
/// 因为查询里 join 了 `artifacts`，裸 `id` 会歧义）。
const QUEUED_COMMENT_COLUMNS: &str = "c.id, c.artifact_id, c.version_seq, c.author, c.body, \
     c.anchor, c.delivery, c.thread_id, c.file_sha256, c.title, \
     c.created_at::text as created_at, c.updated_at::text as updated_at, \
     c.deleted_at::text as deleted_at";

/// 队列口径：`$1` 线程、`$2` 用户、`$3` 时间游标。见 [`ArtifactRepo::queued_comments`]。
///
/// 两条分支刻意不同：
/// - **显式排队**（`thread_id` 就是该线程）：只看 `delivery = 'queued'`，**不看已读**。
///   已读说的是"人看过了"，与"要不要送给 agent"是两件事；否则把一条已投递的评论
///   重新排队（PATCH 回 `queued`）会因为它已经有一条已读记录而永远送不出去。
/// - **老口径**（没写 `thread_id`、制品绑在这个线程上）：迁移前的评论没有这个字段，
///   当时的语义就是"未读即在队列里"，所以这一支保留未读过滤。
const QUEUED_PREDICATE: &str = "c.delivery = 'queued' \
     and c.deleted_at is null \
     and (c.thread_id = $1 \
          or (c.thread_id is null and a.bound_thread_id = $1 \
              and c.created_at > coalesce( \
                  (select r.last_read_at from artifact_reads r \
                   where r.artifact_id = c.artifact_id and r.user_id = $2), \
                  '-infinity'::timestamptz) \
              and not exists( \
                  select 1 from artifact_comment_reads cr \
                  where cr.comment_id = c.id and cr.user_id = $2))) \
     and ($3::text is null or c.created_at > ($3::text)::timestamptz)";

const MESSAGE_COLUMNS: &str = "id, artifact_id, comment_id, seq, author, body, \
     created_at::text as created_at";

const LEFT_OUT_COLUMNS: &str = "path, reason";

const GRANT_COLUMNS: &str = "id, artifact_id, user_id, code, permission, \
     expires_at::text as expires_at, created_at::text as created_at";

#[derive(Debug, Clone, Default)]
pub struct ArtifactRepo;

impl ArtifactRepo {
    /// 插入制品。返回 `false` 表示 id 已存在（调用方决定是 409 还是幂等）。
    pub async fn create(pool: &PgPool, row: &NewArtifactRow) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "insert into artifacts \
                 (id, workspace_id, path, name, title, label, keep_updated, origin_thread_id) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) on conflict (id) do nothing",
        )
        .bind(row.id)
        .bind(row.workspace_id)
        .bind(&row.path)
        .bind(&row.name)
        .bind(&row.title)
        .bind(&row.label)
        .bind(row.keep_updated)
        .bind(row.origin_thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(inserted > 0)
    }

    /// 某工作区下的全部制品（含未发布版本的），按最近修改排序。
    ///
    /// 工作区级制品列表（批次 1b）用它；`workspace_id` 上有索引
    /// （`0006_artifacts.sql` 的 `artifacts_by_workspace`）。
    pub async fn list_by_workspace(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Vec<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "select {ARTIFACT_COLUMNS} from artifacts where workspace_id = $1 \
             order by updated_at desc, id desc"
        ))
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    pub async fn get(pool: &PgPool, artifact_id: Uuid) -> Result<Option<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "select {ARTIFACT_COLUMNS} from artifacts where id = $1"
        ))
        .bind(artifact_id)
        .fetch_optional(pool)
        .await
    }

    /// 改 title/label/keep_updated；`$2/$4` 是"是否本次要改"的开关，
    /// 这样 `null` 能表达"清空"，与省略字段区分开。
    pub async fn update(
        pool: &PgPool,
        artifact_id: Uuid,
        patch: &ArtifactUpdateRow,
    ) -> Result<Option<ArtifactRow>, sqlx::Error> {
        let (set_title, title) = match &patch.title {
            Some(value) => (true, value.as_deref()),
            None => (false, None),
        };
        let (set_label, label) = match &patch.label {
            Some(value) => (true, value.as_deref()),
            None => (false, None),
        };
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "update artifacts set \
                 title = case when $2 then $3 else title end, \
                 label = case when $4 then $5 else label end, \
                 keep_updated = coalesce($6, keep_updated), \
                 updated_at = now() \
             where id = $1 returning {ARTIFACT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(set_title)
        .bind(title)
        .bind(set_label)
        .bind(label)
        .bind(patch.keep_updated)
        .fetch_optional(pool)
        .await
    }

    pub async fn set_binding(
        pool: &PgPool,
        artifact_id: Uuid,
        thread_id: Option<Uuid>,
    ) -> Result<Option<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "update artifacts set bound_thread_id = $2, updated_at = now() \
             where id = $1 returning {ARTIFACT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(thread_id)
        .fetch_optional(pool)
        .await
    }

    /// 记下生成制品的线程：**只在还没有来源时写**（`origin_thread_id is null`）。
    /// 已有来源时返回 `None`，调用方保持原值。
    pub async fn set_origin_thread(
        pool: &PgPool,
        artifact_id: Uuid,
        thread_id: Uuid,
    ) -> Result<Option<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "update artifacts set origin_thread_id = $2, updated_at = now() \
             where id = $1 and origin_thread_id is null returning {ARTIFACT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(thread_id)
        .fetch_optional(pool)
        .await
    }

    /// `code = None` 即 `unshare`：同时清空 `shared_at`。
    pub async fn set_share(
        pool: &PgPool,
        artifact_id: Uuid,
        code: Option<&str>,
    ) -> Result<Option<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "update artifacts set \
                 code = $2, \
                 shared_at = case when $2 is null then null else now() end, \
                 updated_at = now() \
             where id = $1 returning {ARTIFACT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(code)
        .fetch_optional(pool)
        .await
    }

    /// 原子追加版本：锁制品行 → 校验 seq → 插版本 → 更新 `latest_seq`/分享码。
    pub async fn append_version(
        pool: &PgPool,
        version: &NewVersionRow,
        code: &str,
    ) -> Result<AppendOutcome, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let current: Option<(i32,)> =
            sqlx::query_as("select latest_seq from artifacts where id = $1 for update")
                .bind(version.artifact_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((latest_seq,)) = current else {
            return Ok(AppendOutcome::Missing);
        };
        if version.seq != latest_seq + 1 {
            return Ok(AppendOutcome::NotNext);
        }

        sqlx::query(
            "insert into artifact_versions \
                 (artifact_id, seq, entry_path, byte_len, sha256, origin, title, label) \
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(version.artifact_id)
        .bind(version.seq)
        .bind(&version.entry_path)
        .bind(version.byte_len)
        .bind(&version.sha256)
        .bind(&version.origin)
        .bind(&version.title)
        .bind(&version.label)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "update artifacts set latest_seq = $2, code = $3, shared_at = now(), updated_at = now() \
             where id = $1",
        )
        .bind(version.artifact_id)
        .bind(version.seq)
        .bind(code)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(AppendOutcome::Applied)
    }

    pub async fn latest_version(
        pool: &PgPool,
        artifact_id: Uuid,
    ) -> Result<Option<VersionRow>, sqlx::Error> {
        sqlx::query_as::<_, VersionRow>(&format!(
            "select {VERSION_COLUMNS} from artifact_versions \
             where artifact_id = $1 order by seq desc limit 1"
        ))
        .bind(artifact_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn versions(
        pool: &PgPool,
        artifact_id: Uuid,
    ) -> Result<Vec<VersionRow>, sqlx::Error> {
        sqlx::query_as::<_, VersionRow>(&format!(
            "select {VERSION_COLUMNS} from artifact_versions \
             where artifact_id = $1 order by seq asc"
        ))
        .bind(artifact_id)
        .fetch_all(pool)
        .await
    }

    pub async fn open_comment_count(pool: &PgPool, artifact_id: Uuid) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from artifact_comments \
             where artifact_id = $1 and deleted_at is null",
        )
        .bind(artifact_id)
        .fetch_one(pool)
        .await?;
        Ok(count)
    }

    /// 当前用户未读：没有读取记录时视为全部未读（`-infinity`）。
    ///
    /// 单条已读（`artifact_comment_reads`）也算读过——否则"读了一条"之后
    /// 制品详情的 `unread` 不会下降。
    pub async fn unread_count(
        pool: &PgPool,
        artifact_id: Uuid,
        user_id: &str,
    ) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from artifact_comments c \
             where c.artifact_id = $1 and c.deleted_at is null \
               and c.created_at > coalesce( \
                   (select r.last_read_at from artifact_reads r \
                    where r.artifact_id = $1 and r.user_id = $2), \
                   '-infinity'::timestamptz) \
               and not exists ( \
                   select 1 from artifact_comment_reads cr \
                   where cr.comment_id = c.id and cr.user_id = $2)",
        )
        .bind(artifact_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
        Ok(count)
    }

    pub async fn comments(
        pool: &PgPool,
        artifact_id: Uuid,
    ) -> Result<Vec<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "select {COMMENT_COLUMNS} from artifact_comments \
             where artifact_id = $1 and deleted_at is null order by created_at asc, id asc"
        ))
        .bind(artifact_id)
        .fetch_all(pool)
        .await
    }

    pub async fn comment(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "select {COMMENT_COLUMNS} from artifact_comments \
             where artifact_id = $1 and id = $2"
        ))
        .bind(artifact_id)
        .bind(comment_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn insert_comment(pool: &PgPool, row: &NewCommentRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into artifact_comments \
                 (id, artifact_id, version_seq, author, body, anchor, delivery, thread_id, \
                  file_sha256, title) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(row.id)
        .bind(row.artifact_id)
        .bind(row.version_seq)
        .bind(&row.author)
        .bind(&row.body)
        .bind(row.anchor.as_ref())
        .bind(&row.delivery)
        .bind(row.thread_id)
        .bind(&row.file_sha256)
        .bind(&row.title)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 改投递去向：`thread_id` 与 `delivery` 一起写，保证两者自洽
    /// （`queued` 之外一律清空线程，见迁移 0050 的列注释）。
    pub async fn set_comment_delivery(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
        delivery: &str,
        thread_id: Option<Uuid>,
    ) -> Result<Option<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "update artifact_comments \
             set delivery = $3, \
                 thread_id = case when $3 = 'queued' then $4::uuid else null end, \
                 updated_at = now() \
             where artifact_id = $1 and id = $2 and deleted_at is null \
             returning {COMMENT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(comment_id)
        .bind(delivery)
        .bind(thread_id)
        .fetch_optional(pool)
        .await
    }

    /// 某线程排队中、该用户没读的评论（issue #198）：**读**用，不动状态。
    ///
    /// 队列口径见 [`QUEUED_PREDICATE`]：`delivery = queued` 且（线程就是它排的那个，
    /// 或没指定线程而制品绑在这个线程上——迁移前的评论没有 `thread_id`）。
    pub async fn queued_comments(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "select {QUEUED_COMMENT_COLUMNS} from artifact_comments c \
             join artifacts a on a.id = c.artifact_id \
             where {QUEUED_PREDICATE} \
             order by c.created_at asc, c.id asc limit $4"
        ))
        .bind(thread_id)
        .bind(user_id)
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await
    }

    /// 领走某线程排队中的评论（issue #198）：选出 + 置 `sent` + 记已读在
    /// **一条语句**里，并发两次 send 不会拿到同一批（`for update skip locked`）。
    pub async fn deliver_queued_comments(
        pool: &PgPool,
        thread_id: Uuid,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<QueuedCommentRow>, sqlx::Error> {
        sqlx::query_as::<_, QueuedCommentRow>(&format!(
            "with claimed as ( \
                 select c.id from artifact_comments c \
                 join artifacts a on a.id = c.artifact_id \
                 where {QUEUED_PREDICATE} \
                 order by c.created_at asc, c.id asc \
                 limit $4 \
                 for update of c skip locked \
             ), updated as ( \
                 update artifact_comments c \
                 set delivery = 'sent', thread_id = null, updated_at = now() \
                 from claimed \
                 where c.id = claimed.id \
                 returning {QUEUED_COMMENT_COLUMNS} \
             ), marks as ( \
                 insert into artifact_comment_reads (user_id, comment_id) \
                 select $2, id from claimed \
                 on conflict (user_id, comment_id) do update set read_at = now() \
                 returning comment_id \
             ) \
             select updated.*, a.path as artifact_path, \
                    coalesce(( \
                        select jsonb_agg(m.body order by m.seq) \
                        from artifact_comment_messages m \
                        where m.comment_id = updated.id), '[]'::jsonb) as replies \
             from updated join artifacts a on a.id = updated.artifact_id \
             order by updated.created_at asc, updated.id asc"
        ))
        .bind(thread_id)
        .bind(user_id)
        .bind(None::<&str>)
        .bind(limit)
        .fetch_all(pool)
        .await
    }

    /// 领走调用方点名的评论（"立即发送"）：`$1` 用户、`$2` 评论 id 数组。
    ///
    /// 条件与排队领取不同，只看"谁写的"与"还没送过"：
    /// - `author = $1`：评论是调用方写的（制品写权限在 API 层已经判过，这里
    ///   再钉一道，避免点名别人写在别人制品上的评论进对话）；
    /// - `delivery in ('queued','note')`：`sent` 不重复送；`note` 是前端
    ///   "立即发送"的落库形态（先 note，再随 send 投）。
    ///
    /// 与排队领取一样，选出 + 置 `sent` + 记已读在一条语句里，`for update
    /// skip locked` 让并发两次同名 send 不会重复带同一批。
    pub async fn deliver_comments(
        pool: &PgPool,
        user_id: &str,
        comment_ids: &[Uuid],
    ) -> Result<Vec<QueuedCommentRow>, sqlx::Error> {
        sqlx::query_as::<_, QueuedCommentRow>(&format!(
            "with claimed as ( \
                 select c.id from artifact_comments c \
                 where c.id = any($2::uuid[]) \
                   and c.author = $1 \
                   and c.deleted_at is null \
                   and c.delivery in ('queued', 'note') \
                 order by c.created_at asc, c.id asc \
                 for update of c skip locked \
             ), updated as ( \
                 update artifact_comments c \
                 set delivery = 'sent', thread_id = null, updated_at = now() \
                 from claimed \
                 where c.id = claimed.id \
                 returning {QUEUED_COMMENT_COLUMNS} \
             ), marks as ( \
                 insert into artifact_comment_reads (user_id, comment_id) \
                 select $1, id from claimed \
                 on conflict (user_id, comment_id) do update set read_at = now() \
                 returning comment_id \
             ) \
             select updated.*, a.path as artifact_path, \
                    coalesce(( \
                        select jsonb_agg(m.body order by m.seq) \
                        from artifact_comment_messages m \
                        where m.comment_id = updated.id), '[]'::jsonb) as replies \
             from updated join artifacts a on a.id = updated.artifact_id \
             order by updated.created_at asc, updated.id asc"
        ))
        .bind(user_id)
        .bind(comment_ids)
        .fetch_all(pool)
        .await
    }

    /// 只改正文；已软删的评论不可再改（返回 `None`）。
    pub async fn update_comment(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
        body: &str,
    ) -> Result<Option<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "update artifact_comments set body = $3, updated_at = now() \
             where artifact_id = $1 and id = $2 and deleted_at is null \
             returning {COMMENT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(comment_id)
        .bind(body)
        .fetch_optional(pool)
        .await
    }

    /// 软删：`deleted_at` 只写一次，重复删除返回 `None`。
    pub async fn delete_comment(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "update artifact_comments set deleted_at = now(), updated_at = now() \
             where artifact_id = $1 and id = $2 and deleted_at is null \
             returning {COMMENT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(comment_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn mark_read(
        pool: &PgPool,
        artifact_id: Uuid,
        user_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into artifact_reads (user_id, artifact_id, last_read_at) \
             values ($1, $2, now()) \
             on conflict (user_id, artifact_id) do update set last_read_at = now()",
        )
        .bind(user_id)
        .bind(artifact_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    // ------------------------------------------------------------ 批次 4b

    /// 绑定了该线程的全部制品（`artifact_versions` 不参与）。
    pub async fn list_by_thread(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Vec<ArtifactRow>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactRow>(&format!(
            "select {ARTIFACT_COLUMNS} from artifacts where bound_thread_id = $1 \
             order by updated_at desc, id desc"
        ))
        .bind(thread_id)
        .fetch_all(pool)
        .await
    }

    pub async fn comment_messages(
        pool: &PgPool,
        artifact_id: Uuid,
    ) -> Result<Vec<CommentMessageRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentMessageRow>(&format!(
            "select {MESSAGE_COLUMNS} from artifact_comment_messages \
             where artifact_id = $1 order by comment_id asc, seq asc"
        ))
        .bind(artifact_id)
        .fetch_all(pool)
        .await
    }

    /// 追加一条消息：`seq` 在同一条 SQL 里取 `max(seq) + 1`。
    ///
    /// 评论不存在/已软删时 `insert … select` 选中 0 行，返回 `None`。
    /// 并发撞上 `unique (comment_id, seq)` 由调用方映射成 409。
    pub async fn insert_comment_message(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<CommentMessageRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentMessageRow>(&format!(
            "insert into artifact_comment_messages \
                 (id, artifact_id, comment_id, seq, author, body) \
             select $1, $2, c.id, \
                    coalesce((select max(seq) from artifact_comment_messages \
                              where comment_id = $3), 0) + 1, \
                    $4, $5 \
             from artifact_comments c \
             where c.id = $3 and c.artifact_id = $2 and c.deleted_at is null \
             returning {MESSAGE_COLUMNS}"
        ))
        .bind(message_id)
        .bind(artifact_id)
        .bind(comment_id)
        .bind(author)
        .bind(body)
        .fetch_optional(pool)
        .await
    }

    /// 单条已读：upsert，重复标记幂等。返回是否命中一条未删评论。
    pub async fn mark_comment_read(
        pool: &PgPool,
        artifact_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "insert into artifact_comment_reads (user_id, comment_id) \
             select $1, c.id from artifact_comments c \
             where c.id = $2 and c.artifact_id = $3 and c.deleted_at is null \
             on conflict (user_id, comment_id) do update set read_at = now()",
        )
        .bind(user_id)
        .bind(comment_id)
        .bind(artifact_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 未读评论：制品级批量已读与单条已读取并集；`after` 是严格大于的时间游标。
    pub async fn unread_comments(
        pool: &PgPool,
        artifact_id: Uuid,
        user_id: &str,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CommentRow>, sqlx::Error> {
        sqlx::query_as::<_, CommentRow>(&format!(
            "select {COMMENT_COLUMNS} from artifact_comments c \
             where c.artifact_id = $1 and c.deleted_at is null \
               and c.created_at > coalesce( \
                   (select r.last_read_at from artifact_reads r \
                    where r.artifact_id = $1 and r.user_id = $2), \
                   '-infinity'::timestamptz) \
               and not exists ( \
                   select 1 from artifact_comment_reads cr \
                   where cr.comment_id = c.id and cr.user_id = $2) \
               and ($3::text is null or c.created_at > ($3::text)::timestamptz) \
             order by c.created_at asc, c.id asc limit $4"
        ))
        .bind(artifact_id)
        .bind(user_id)
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await
    }

    /// 一次发布写一批排除项（`unnest` 两列，空列表即 no-op）。
    pub async fn record_left_out(
        pool: &PgPool,
        artifact_id: Uuid,
        version_seq: i32,
        paths: &[String],
        reasons: &[String],
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into artifact_left_out (artifact_id, version_seq, path, reason) \
             select $1::uuid, $2::integer, * from unnest($3::text[], $4::text[]) \
             on conflict do nothing",
        )
        .bind(artifact_id)
        .bind(version_seq)
        .bind(paths)
        .bind(reasons)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn left_out(
        pool: &PgPool,
        artifact_id: Uuid,
        version_seq: i32,
    ) -> Result<Vec<LeftOutRow>, sqlx::Error> {
        sqlx::query_as::<_, LeftOutRow>(&format!(
            "select {LEFT_OUT_COLUMNS} from artifact_left_out \
             where artifact_id = $1 and version_seq = $2 order by path asc"
        ))
        .bind(artifact_id)
        .bind(version_seq)
        .fetch_all(pool)
        .await
    }

    /// 同一目标（用户或匿名）的既有授权；幂等复用。
    pub async fn grant_by_target(
        pool: &PgPool,
        artifact_id: Uuid,
        user_id: Option<&str>,
    ) -> Result<Option<GrantRow>, sqlx::Error> {
        sqlx::query_as::<_, GrantRow>(&format!(
            "select {GRANT_COLUMNS} from artifact_grants \
             where artifact_id = $1 and coalesce(user_id, '') = coalesce($2, '')"
        ))
        .bind(artifact_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn grant_by_id(
        pool: &PgPool,
        grant_id: Uuid,
    ) -> Result<Option<GrantRow>, sqlx::Error> {
        sqlx::query_as::<_, GrantRow>(&format!(
            "select {GRANT_COLUMNS} from artifact_grants where id = $1"
        ))
        .bind(grant_id)
        .fetch_optional(pool)
        .await
    }

    /// 插入授权；`false` = 撞了唯一约束（目标已授权或分享码重复）。
    pub async fn insert_grant(
        pool: &PgPool,
        grant_id: Uuid,
        artifact_id: Uuid,
        user_id: Option<&str>,
        code: &str,
        expires_at: &str,
    ) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "insert into artifact_grants (id, artifact_id, user_id, code, expires_at) \
             values ($1, $2, $3, $4, ($5::text)::timestamptz) \
             on conflict do nothing",
        )
        .bind(grant_id)
        .bind(artifact_id)
        .bind(user_id)
        .bind(code)
        .bind(expires_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(inserted > 0)
    }
}

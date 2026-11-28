//! Git review 仓储（迁移 `0041_code_reviews.sql`）。
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct ReviewRow {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub thread_id: Uuid,
    pub bot_id: Option<Uuid>,
    pub repo_path: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub status: String,
    pub created_by: String,
    pub created_at: String,
    pub sent_at: Option<String>,
    pub closed_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewReviewRow<'a> {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub thread_id: Uuid,
    pub bot_id: Option<Uuid>,
    pub repo_path: &'a str,
    pub base_ref: &'a str,
    pub base_sha: &'a str,
    pub head_sha: &'a str,
    pub created_by: &'a str,
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewCommentRow {
    pub id: Uuid,
    pub review_id: Uuid,
    pub path: String,
    pub side: Option<String>,
    pub line: Option<i32>,
    pub blob_sha: Option<String>,
    pub body: String,
    pub author: String,
    pub resolved_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewReviewCommentRow<'a> {
    pub id: Uuid,
    pub review_id: Uuid,
    pub path: &'a str,
    pub side: Option<&'a str>,
    pub line: Option<i32>,
    pub blob_sha: Option<&'a str>,
    pub body: &'a str,
    pub author: &'a str,
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewCommentMessageRow {
    pub id: Uuid,
    pub review_id: Uuid,
    pub comment_id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

const REVIEW_COLUMNS: &str = "id, workspace_id, thread_id, bot_id, repo_path, base_ref, base_sha, head_sha, status, created_by, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, case when sent_at is null then null else to_char(sent_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') end as sent_at, case when closed_at is null then null else to_char(closed_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') end as closed_at";
const COMMENT_COLUMNS: &str = "id, review_id, path, side, line, blob_sha, body, author, case when resolved_at is null then null else to_char(resolved_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') end as resolved_at, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";
const MESSAGE_COLUMNS: &str = "id, review_id, comment_id, seq, author, body, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at";

#[derive(Debug, Clone, Default)]
pub struct ReviewRepo;

impl ReviewRepo {
    pub async fn create(pool: &PgPool, new: &NewReviewRow<'_>) -> Result<ReviewRow, sqlx::Error> {
        sqlx::query_as::<_, ReviewRow>(&format!(
            "insert into code_reviews (id, workspace_id, thread_id, bot_id, repo_path, base_ref, base_sha, head_sha, created_by) values ($1,$2,$3,$4,$5,$6,$7,$8,$9) on conflict (thread_id, base_sha, head_sha) do update set repo_path=excluded.repo_path, base_ref=excluded.base_ref, bot_id=excluded.bot_id returning {REVIEW_COLUMNS}"
        )).bind(new.id).bind(new.workspace_id).bind(new.thread_id).bind(new.bot_id).bind(new.repo_path).bind(new.base_ref).bind(new.base_sha).bind(new.head_sha).bind(new.created_by).fetch_one(pool).await
    }
    pub async fn get(
        pool: &PgPool,
        id: Uuid,
        workspace_id: Uuid,
    ) -> Result<Option<ReviewRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewRow>(&format!(
            "select {REVIEW_COLUMNS} from code_reviews where id=$1 and workspace_id=$2"
        ))
        .bind(id)
        .bind(workspace_id)
        .fetch_optional(pool)
        .await
    }
    pub async fn list_for_thread(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Vec<ReviewRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewRow>(&format!("select {REVIEW_COLUMNS} from code_reviews where thread_id=$1 order by created_at desc, id desc")).bind(thread_id).fetch_all(pool).await
    }
    pub async fn mark_sent(
        pool: &PgPool,
        id: Uuid,
        workspace_id: Uuid,
    ) -> Result<Option<ReviewRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewRow>(&format!("update code_reviews set status='sent', sent_at=coalesce(sent_at, now()) where id=$1 and workspace_id=$2 and status in ('open','sent') returning {REVIEW_COLUMNS}")).bind(id).bind(workspace_id).fetch_optional(pool).await
    }
    pub async fn list_comments(
        pool: &PgPool,
        review_id: Uuid,
    ) -> Result<Vec<ReviewCommentRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewCommentRow>(&format!("select {COMMENT_COLUMNS} from code_review_comments where review_id=$1 order by created_at asc, id asc")).bind(review_id).fetch_all(pool).await
    }
    pub async fn add_comment(
        pool: &PgPool,
        new: &NewReviewCommentRow<'_>,
    ) -> Result<ReviewCommentRow, sqlx::Error> {
        sqlx::query_as::<_, ReviewCommentRow>(&format!("insert into code_review_comments (id, review_id, path, side, line, blob_sha, body, author) values ($1,$2,$3,$4,$5,$6,$7,$8) returning {COMMENT_COLUMNS}")).bind(new.id).bind(new.review_id).bind(new.path).bind(new.side).bind(new.line).bind(new.blob_sha).bind(new.body).bind(new.author).fetch_one(pool).await
    }
    pub async fn update_comment(
        pool: &PgPool,
        review_id: Uuid,
        comment_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<ReviewCommentRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewCommentRow>(&format!("update code_review_comments set body=$4, updated_at=now() where id=$1 and review_id=$2 and author=$3 returning {COMMENT_COLUMNS}")).bind(comment_id).bind(review_id).bind(author).bind(body).fetch_optional(pool).await
    }
    pub async fn set_comment_resolved(
        pool: &PgPool,
        review_id: Uuid,
        comment_id: Uuid,
        author: &str,
        resolved: bool,
    ) -> Result<Option<ReviewCommentRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewCommentRow>(&format!("update code_review_comments set resolved_at=case when $4 then now() else null end, updated_at=now() where id=$1 and review_id=$2 and author=$3 returning {COMMENT_COLUMNS}")).bind(comment_id).bind(review_id).bind(author).bind(resolved).fetch_optional(pool).await
    }
    pub async fn list_messages(
        pool: &PgPool,
        review_id: Uuid,
    ) -> Result<Vec<ReviewCommentMessageRow>, sqlx::Error> {
        sqlx::query_as::<_, ReviewCommentMessageRow>(&format!("select {MESSAGE_COLUMNS} from code_review_comment_messages where review_id=$1 order by comment_id asc, seq asc")).bind(review_id).fetch_all(pool).await
    }
    pub async fn add_message(
        pool: &PgPool,
        review_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<ReviewCommentMessageRow>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from code_review_comments where id=$1 and review_id=$2)",
        )
        .bind(comment_id)
        .bind(review_id)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            tx.rollback().await?;
            return Ok(None);
        }
        let next: i32 = sqlx::query_scalar(
            "select coalesce(max(seq),0)+1 from code_review_comment_messages where comment_id=$1",
        )
        .bind(comment_id)
        .fetch_one(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, ReviewCommentMessageRow>(&format!("insert into code_review_comment_messages (id, review_id, comment_id, seq, author, body) values ($1,$2,$3,$4,$5,$6) returning {MESSAGE_COLUMNS}")).bind(message_id).bind(review_id).bind(comment_id).bind(next).bind(author).bind(body).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(row))
    }
    pub async fn mark_read(
        pool: &PgPool,
        review_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from code_review_comments where id=$1 and review_id=$2)",
        )
        .bind(comment_id)
        .bind(review_id)
        .fetch_one(pool)
        .await?;
        if !exists {
            return Ok(false);
        }
        sqlx::query("insert into code_review_comment_reads (user_id, comment_id) values ($1,$2) on conflict (user_id, comment_id) do nothing").bind(user_id).bind(comment_id).execute(pool).await?;
        Ok(true)
    }
    pub async fn read_comment_ids(
        pool: &PgPool,
        review_id: Uuid,
        user_id: &str,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar("select r.comment_id from code_review_comment_reads r join code_review_comments c on c.id=r.comment_id where c.review_id=$1 and r.user_id=$2").bind(review_id).bind(user_id).fetch_all(pool).await
    }
}

//! 工作区仓储。
//!
//! 并发原语（对应迁移 `0004_workspaces.sql`）：
//! - `workspaces_one_home_per_user`：每个用户最多一间 `home`，
//!   `ensure_home` 用 `insert … on conflict (user_id) where name = 'home' do nothing`
//!   一次往返完成"没有就建、有就取"，不先查再插（会有竞态）；
//! - `(user_id, updated_at desc)`：列表按最近修改排序。
//!
//! 归属校验写在 SQL 的 `where` 里（`user_id = $n`），不靠调用方先查后判。
//!
//! 时间列统一由 SQL 产出 RFC 3339（UTC，毫秒）：契约要求这个形状，
//! 而 `timestamptz::text` 给的是 `2026-11-26 21:00:00+08`（不是 RFC 3339）。

use roostbot_core::WorkspaceId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub description: Option<String>,
    /// `read_only` / `workspace_write` / `full`（数据库 check 保证取值）。
    pub access: String,
    /// 工作区跑在哪台电脑上。`None` = 没有执行面的部署（本地 / 测试）。
    pub computer_id: Option<Uuid>,
    /// 电脑内目录名（同用户内按 casefold 唯一）。旧行等于 `id::text`。
    pub dir_name: String,
    pub root_path: String,
    /// `starting` / `ready` / `stopped` / `error`。
    pub status: String,
    /// RFC 3339（UTC，毫秒）。
    pub created_at: String,
    /// RFC 3339（UTC，毫秒）。
    pub updated_at: String,
}

/// 新增工作区。`root_path` 由调用方（服务端）决定。
#[derive(Debug, Clone, Copy)]
pub struct NewWorkspace<'a> {
    pub id: WorkspaceId,
    pub user_id: &'a str,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub access: &'a str,
    /// 电脑内目录名；由 API 层按 [`workspace_folder_name`] 规则算好。
    pub dir_name: &'a str,
    /// 绑定的电脑；`None` = 没有执行面的部署。
    pub computer_id: Option<Uuid>,
    pub root_path: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceRepo;

impl WorkspaceRepo {
    /// 建工作区。同用户重复的 `home` 会撞部分唯一索引（23505 → 409）。
    pub async fn create(
        pool: &PgPool,
        new: &NewWorkspace<'_>,
    ) -> Result<WorkspaceRow, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceRow>(
            "insert into workspaces (id, user_id, name, description, access, dir_name, computer_id, root_path) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             returning id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at",
        )
        .bind(new.id.as_uuid())
        .bind(new.user_id)
        .bind(new.name)
        .bind(new.description)
        .bind(new.access)
        .bind(new.dir_name)
        .bind(new.computer_id)
        .bind(new.root_path)
        .fetch_one(pool)
        .await
    }

    pub async fn get(
        pool: &PgPool,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceRow>(
            "select id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at \
             from workspaces where id = $1",
        )
        .bind(workspace_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    pub async fn list_by_user(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceRow>(
            "select id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at \
             from workspaces where user_id = $1 \
             order by position asc nulls last, updated_at desc, id desc limit $2",
        )
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 改名字/描述/权限/目录名/绑定。返回 `None` = 工作区不存在或不属于该用户（统一 404）。
    ///
    /// 字段直传是故意的：这一层就是"把一行写回去"，再包一个结构体只是多一层。
    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        pool: &PgPool,
        workspace_id: WorkspaceId,
        user_id: &str,
        name: &str,
        description: Option<&str>,
        access: &str,
        dir_name: &str,
        computer_id: Option<Uuid>,
        root_path: &str,
    ) -> Result<Option<WorkspaceRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceRow>(
            "update workspaces set name = $3, description = $4, access = $5, \
                 dir_name = $6, computer_id = $7, root_path = $8, updated_at = now() \
             where id = $1 and user_id = $2 \
             returning id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at",
        )
        .bind(workspace_id.as_uuid())
        .bind(user_id)
        .bind(name)
        .bind(description)
        .bind(access)
        .bind(dir_name)
        .bind(computer_id)
        .bind(root_path)
        .fetch_optional(pool)
        .await
    }

    /// 删除。`false` = 不存在或不属于该用户。
    ///
    /// 只删元数据，**不删 `root_path` 下的文件**：删目录不可回滚，
    /// 由调用方决定是否另行清理（后续批次的垃圾回收）。
    pub async fn delete(
        pool: &PgPool,
        workspace_id: WorkspaceId,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("delete from workspaces where id = $1 and user_id = $2")
            .bind(workspace_id.as_uuid())
            .bind(user_id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 整批写 `position`：一条 UPDATE + `unnest … with ordinality`，事务内完成。
    ///
    /// 只更新属于该用户的 id；列表顺序因此由数据库决定，不靠客户端回读
    /// （`list_by_user` 按 `position nulls last, updated_at desc` 排）。
    pub async fn reorder(pool: &PgPool, user_id: &str, ids: &[Uuid]) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "update workspaces w \
             set position = (data.ord - 1)::integer \
             from (select id, ord from unnest($1::uuid[]) with ordinality as t(id, ord)) data \
             where w.id = data.id and w.user_id = $2",
        )
        .bind(ids)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 幂等地取（或建）该用户的 `home`。
    ///
    /// `root_path` 由调用方按 `id` 算好：并发时只有一个 insert 真正生效，
    /// 另一个请求的 `id` 会被丢弃（返回的是已存在那间的行）。
    pub async fn ensure_home(
        pool: &PgPool,
        new: &NewWorkspace<'_>,
    ) -> Result<WorkspaceRow, sqlx::Error> {
        let inserted = sqlx::query_as::<_, WorkspaceRow>(
            "insert into workspaces (id, user_id, name, description, access, dir_name, computer_id, root_path) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             on conflict (user_id) where name = 'home' do nothing \
             returning id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at",
        )
        .bind(new.id.as_uuid())
        .bind(new.user_id)
        .bind(new.name)
        .bind(new.description)
        .bind(new.access)
        .bind(new.dir_name)
        .bind(new.computer_id)
        .bind(new.root_path)
        .fetch_optional(pool)
        .await?;

        if let Some(row) = inserted {
            return Ok(row);
        }

        // 冲突分支（另一个请求先建好了）：读回那间。
        sqlx::query_as::<_, WorkspaceRow>(
            "select id, user_id, name, description, access, computer_id, dir_name, root_path, status, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at \
             from workspaces where user_id = $1 and name = 'home'",
        )
        .bind(new.user_id)
        .fetch_one(pool)
        .await
    }
}

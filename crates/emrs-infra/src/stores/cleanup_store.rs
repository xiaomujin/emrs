//! 扫描清理的源级读写：按库分页列出本地媒体源，并按事务内的条件删除单条源。
//!
//! 删除检测不能在事务外缓存「源仍存在且仍属于某条目」的判断：扫描、探测或重刮
//! 随时可能替换 `media_source` 行。这里把身份校验与全部删除放进同一事务，先以
//! 条件 `DELETE` 的受影响行数确认快照仍有效，再继续清理；任何数据库错误都通过
//! `?` 返回并回滚整笔事务。
//!
//! 占位符按方言显式选取：SQLite / PostgreSQL 共用 `$1`、`$2`…，MySQL 用 `?`。
//! 两套 SQL 都在调用点完整写出，不做运行期字符串替换。

use anyhow::Context;

use crate::db::{Db, Dialect};

/// 一条本地媒体源在清理前的快照，含库归属与源身份字段。
///
/// `library_id` 来自 `media_source.item_id` 关联的 `item.library_id`；`path` 只取
/// `protocol = 'file'` 且非 NULL 的本地路径。快照只记录「上次看到的身份」，
/// 真正删除时 [`remove_if_unchanged`] 会在事务内重新校验全部字段。
#[derive(sqlx::FromRow, Debug, Clone)]
pub struct CleanupSource {
    /// `media_source.id`。
    pub id: i64,
    /// 所属条目 `media_source.item_id`。
    pub item_id: i64,
    /// 条目归属的媒体库 `item.library_id`（`media_source` 表本身不存库 id）。
    pub library_id: i64,
    /// 源的稳定身份 `media_source.uuid`。
    pub uuid: String,
    /// 本地文件路径 `media_source.path`（非 NULL）。
    pub path: String,
    /// 扫描时记录的源名称 `media_source.name`。
    pub name: String,
}

/// 按方言选择显式写好的 SQL 版本：SQLite/PostgreSQL 用 `$n`，MySQL 用 `?`。
fn sql_for<'a>(dialect: Dialect, sqlite_pg: &'a str, mysql: &'a str) -> &'a str {
    match dialect {
        Dialect::Sqlite | Dialect::Postgres => sqlite_pg,
        Dialect::Mysql => mysql,
    }
}

/// 按 `id` 游标分页读取指定媒体库的本地文件源快照。
///
/// 只返回 `protocol = 'file'`、`path` 非 NULL 且所属条目仍挂在 `library_id` 下的
/// 源；按 `media_source.id` 升序取 `id > after_id` 的前 `limit` 条。`limit <= 0`
/// 返回空批。本函数只做本地源枚举（库归属经 `item` 关联确认）；条目是否仍可随
/// 最后一源清理由 [`remove_if_unchanged`] 在事务内判定。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn list_local_sources(
    db: &Db,
    library_id: i64,
    after_id: i64,
    limit: i64,
) -> anyhow::Result<Vec<CleanupSource>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let sql = sql_for(
        db.dialect(),
        "SELECT ms.id AS id, ms.item_id AS item_id, i.library_id AS library_id, \
                ms.uuid AS uuid, ms.path AS path, ms.name AS name \
         FROM media_source ms JOIN item i ON i.id = ms.item_id \
         WHERE i.library_id = $1 AND ms.protocol = 'file' AND ms.path IS NOT NULL \
           AND ms.id > $2 ORDER BY ms.id ASC LIMIT $3",
        "SELECT ms.id AS id, ms.item_id AS item_id, i.library_id AS library_id, \
                ms.uuid AS uuid, ms.path AS path, ms.name AS name \
         FROM media_source ms JOIN item i ON i.id = ms.item_id \
         WHERE i.library_id = ? AND ms.protocol = 'file' AND ms.path IS NOT NULL \
           AND ms.id > ? ORDER BY ms.id ASC LIMIT ?",
    );
    let rows = sqlx::query_as::<_, CleanupSource>(sql)
        .bind(library_id)
        .bind(after_id)
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .context("按库列出本地媒体源失败")?;
    Ok(rows)
}

/// 仅当快照仍与数据库一致时，在同一事务内删除这一条本地源并做相应清理。
///
/// 事务内先执行带全部身份条件的 `DELETE media_source`：`id`、`item_id`、`uuid`、
/// `name`、`path` 必须与快照一致，`protocol = 'file'`，且所属条目仍存在、仍在同一
/// 媒体库（`library_id` 一致）、仍是非虚拟的 `movie` 或 `episode`。受影响行数不是
/// 1 时返回 `Ok(false)`（事务随 `Transaction` 离开作用域自动回滚），不触碰字幕、
/// 条目或其他源。
///
/// 条件删除成功后，只清理这条源的 `external_subtitle`；随后直接执行带
/// `NOT EXISTS` 的条件 `DELETE item`，由同一条语句裁决「无任何子节点、无任何剩余
/// `media_source`、本库真实 `movie`/`episode`」，不再另做一次 COUNT 查询。受影响
/// 行数为 1 时，条目确由本事务删除，才清理它的 `item_image`（`parent_type = 'item'`）、
/// `item_genre` / `item_people` / `item_studio` / `item_tag` 关联与
/// `user_item_data`。不递归删除父子节点：仍有子节点的条目及其关联数据保持原样，
/// 仅删除已匹配的源。共享规范表（`genre` / `people` / `studio` / `tag`）不动。
///
/// 任何数据库错误都通过 `?` 提前返回 `Err`，`Transaction` 析构时自动回滚，错误链
/// 保留底层 sqlx 原因与调用点上下文。
///
/// # Errors
///
/// 开启事务、任一删除或查询、提交失败时返回错误；出错时事务内已执行的修改全部撤销。
pub async fn remove_if_unchanged(db: &Db, source: &CleanupSource) -> anyhow::Result<bool> {
    let dialect = db.dialect();
    let mut tx = db.pool().begin().await.context("开启媒体源清理事务失败")?;

    // 1. 在同一事务内重新校验源身份 + 库归属 + 真实 movie/episode，再条件删除源。
    let deleted_source = sqlx::query(sql_for(
        dialect,
        "DELETE FROM media_source \
         WHERE id = $1 AND item_id = $2 AND uuid = $3 AND name = $4 AND path = $5 \
           AND protocol = 'file' \
           AND EXISTS ( \
               SELECT 1 FROM item \
               WHERE item.id = $6 AND item.library_id = $7 \
                 AND item.type IN ('movie', 'episode') AND item.is_virtual = FALSE \
           )",
        "DELETE FROM media_source \
         WHERE id = ? AND item_id = ? AND uuid = ? AND name = ? AND path = ? \
           AND protocol = 'file' \
           AND EXISTS ( \
               SELECT 1 FROM item \
               WHERE item.id = ? AND item.library_id = ? \
                 AND item.type IN ('movie', 'episode') AND item.is_virtual = FALSE \
           )",
    ))
    .bind(source.id)
    .bind(source.item_id)
    .bind(&source.uuid)
    .bind(&source.name)
    .bind(&source.path)
    .bind(source.item_id)
    .bind(source.library_id)
    .execute(&mut *tx)
    .await
    .context("清理媒体源：条件删除 media_source 失败")?;
    if deleted_source.rows_affected() != 1 {
        // 快照过期（源已删/被替换，或条目、库、协议、路径已变化）：什么都不改，
        // 返回时 Transaction 自动回滚这条未命中任何行的删除。
        return Ok(false);
    }

    // 2. 只清理本事务刚删掉这条源的外挂字幕；0 条字幕是正常情况。
    sqlx::query(sql_for(
        dialect,
        "DELETE FROM external_subtitle WHERE media_source_id = $1",
        "DELETE FROM external_subtitle WHERE media_source_id = ?",
    ))
    .bind(source.id)
    .execute(&mut *tx)
    .await
    .context("清理媒体源：删除 external_subtitle 失败")?;

    // 3. 条件删除条目：NOT EXISTS 同时保证无子节点、无剩余源；受影响行数裁决是否
    //    进入关联数据清理。MySQL 不允许在子查询里 SELECT 被删的同名表，改用等价的
    //    多表自连接；SQLite/PostgreSQL 共用 $n 版本。
    let deleted_item = match dialect {
        Dialect::Mysql => {
            sqlx::query(
                "DELETE i FROM item i \
             LEFT JOIN item child ON child.parent_id = i.id \
             LEFT JOIN media_source ms ON ms.item_id = i.id \
             WHERE i.id = ? AND i.library_id = ? AND i.is_virtual = FALSE \
               AND i.type IN ('movie', 'episode') \
               AND child.id IS NULL AND ms.id IS NULL",
            )
            .bind(source.item_id)
            .bind(source.library_id)
            .execute(&mut *tx)
            .await
        }
        Dialect::Sqlite | Dialect::Postgres => {
            sqlx::query(
                "DELETE FROM item \
             WHERE id = $1 AND library_id = $2 AND is_virtual = FALSE \
               AND type IN ('movie', 'episode') \
               AND NOT EXISTS (SELECT 1 FROM item child WHERE child.parent_id = $3) \
               AND NOT EXISTS (SELECT 1 FROM media_source ms WHERE ms.item_id = $4)",
            )
            .bind(source.item_id)
            .bind(source.library_id)
            .bind(source.item_id)
            .bind(source.item_id)
            .execute(&mut *tx)
            .await
        }
    }
    .context("清理媒体源：条件删除 item 失败")?;

    if deleted_item.rows_affected() == 1 {
        // 4. 条目确由本事务删除，才清理它的图片、分类关联和用户数据。
        for (table, sqlite_pg, mysql) in [
            (
                "item_image",
                "DELETE FROM item_image WHERE parent_type = 'item' AND parent_id = $1",
                "DELETE FROM item_image WHERE parent_type = 'item' AND parent_id = ?",
            ),
            (
                "item_genre",
                "DELETE FROM item_genre WHERE item_id = $1",
                "DELETE FROM item_genre WHERE item_id = ?",
            ),
            (
                "item_people",
                "DELETE FROM item_people WHERE item_id = $1",
                "DELETE FROM item_people WHERE item_id = ?",
            ),
            (
                "item_studio",
                "DELETE FROM item_studio WHERE item_id = $1",
                "DELETE FROM item_studio WHERE item_id = ?",
            ),
            (
                "item_tag",
                "DELETE FROM item_tag WHERE item_id = $1",
                "DELETE FROM item_tag WHERE item_id = ?",
            ),
            (
                "user_item_data",
                "DELETE FROM user_item_data WHERE item_id = $1",
                "DELETE FROM user_item_data WHERE item_id = ?",
            ),
        ] {
            sqlx::query(sql_for(dialect, sqlite_pg, mysql))
                .bind(source.item_id)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("清理媒体源：删除 {table} 失败"))?;
        }
    }

    tx.commit().await.context("提交媒体源清理事务失败")?;
    Ok(true)
}

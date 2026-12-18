//! user_item_data UPSERT：收藏 / 已看 / 进度。
//!
//! 新表 `user_item_data` 统一旧 `user_video_record` + `favorites`，唯一键
//! `(user_id, item_id)`。本模块以统一 `item_id` 粒度操作（movie/series/episode
//! 均为 item.id），供路由与业务层直接调用。
//!
//! 方言说明：sqlx `Any` 不会重写占位符，也不会把 SQLite 的 `INSERT OR IGNORE`
//! 翻成其它方言，更不会自动把 ISO 文本转成 MySQL/PG 的时间戳或把 PG `BOOLEAN`
//! 解成整数。因此本模块按 [`Dialect`] 显式选择 SQL 与绑定类型：
//! - SQLite：`INSERT ... ON CONFLICT (user_id, item_id) DO NOTHING`，只忽略唯一键冲突
//!   （NOT NULL/CHECK 等其它约束错误照常返回），时间仍绑 `format_time_now()` 的 ISO 文本，
//!   布尔以 0/1 整数读写；
//! - MySQL：`INSERT ... ON DUPLICATE KEY UPDATE user_id = user_id`（键列自赋值，无副作用，
//!   不会连数据/约束错误一起吞掉），时间由 `NOW(6)` 生成，布尔以 0/1 整数读写，
//!   读回用 `DATE_FORMAT` 转文本；
//! - PostgreSQL：`INSERT ... ON CONFLICT (user_id, item_id) DO NOTHING`，时间由
//!   `CURRENT_TIMESTAMP` 生成，布尔以 `bool` 绑定并写 `TRUE`/`FALSE`，读回用
//!   `CASE WHEN ... THEN 1 ELSE 0 END` 映射成 0/1，时间戳 `CAST` 成文本且保留 NULL。
//!
//! UPSERT 策略保持「先插空行、再按列更新」：插入语句只负责补一行默认值，
//! 每条 UPDATE 只改本操作涉及的列（开播用 `play_count = play_count + 1`），
//! 不跨用户、不读取旧值再回写，因此并发下不会互相覆盖收藏/已看/进度。

use anyhow::{Context, Result};

use crate::db::{Db, Dialect};

/// 新增用户条目的方言 SQL。
///
/// SQLite 仍显式绑定 `format_time_now()` 的 ISO 文本（与旧行为一致）；MySQL/PG 只写
/// `(user_id, item_id)`，布尔、计数与时间列均取迁移里的默认值。
fn insert_row_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "INSERT INTO user_item_data \
             (user_id, item_id, played, play_count, is_favorite, created_at, updated_at) \
             VALUES (?, ?, 0, 0, 0, ?, ?) \
             ON CONFLICT (user_id, item_id) DO NOTHING"
        }
        Dialect::Mysql => {
            "INSERT INTO user_item_data (user_id, item_id) VALUES (?, ?) \
             ON DUPLICATE KEY UPDATE user_id = user_id"
        }
        Dialect::Postgres => {
            "INSERT INTO user_item_data (user_id, item_id) VALUES ($1, $2) \
             ON CONFLICT (user_id, item_id) DO NOTHING"
        }
    }
}

/// 记录进度的 UPDATE：SQLite 绑 ISO 文本，MySQL/PG 由数据库生成当前时间。
fn progress_update_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "UPDATE user_item_data \
             SET playback_position_ticks = ?, played = ?, last_played_date = ?, updated_at = ? \
             WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Mysql => {
            "UPDATE user_item_data \
             SET playback_position_ticks = ?, played = ?, \
                 last_played_date = NOW(6), updated_at = NOW(6) \
             WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Postgres => {
            "UPDATE user_item_data \
             SET playback_position_ticks = $1, played = $2, \
                 last_played_date = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
             WHERE user_id = $3 AND item_id = $4"
        }
    }
}

/// 开播计数的 UPDATE：只增 `play_count` 并刷新实际播放时间。
fn started_update_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "UPDATE user_item_data \
             SET play_count = play_count + 1, last_played_date = ?, updated_at = ? \
             WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Mysql => {
            "UPDATE user_item_data \
             SET play_count = play_count + 1, \
                 last_played_date = NOW(6), updated_at = NOW(6) \
             WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Postgres => {
            "UPDATE user_item_data \
             SET play_count = play_count + 1, \
                 last_played_date = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
             WHERE user_id = $1 AND item_id = $2"
        }
    }
}

/// 收藏切换的 UPDATE：只改 `is_favorite`，不触碰任何时间列。
fn favorite_update_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite | Dialect::Mysql => {
            "UPDATE user_item_data SET is_favorite = ? WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Postgres => {
            "UPDATE user_item_data SET is_favorite = $1 WHERE user_id = $2 AND item_id = $3"
        }
    }
}

/// 已看/未看的 UPDATE；PG 用布尔字面量，SQLite/MySQL 保持 0/1。
fn played_update_sql(dialect: Dialect, played: bool) -> &'static str {
    match (dialect, played) {
        (Dialect::Sqlite, true) => {
            "UPDATE user_item_data \
             SET played = 1, last_played_date = ?, updated_at = ? \
             WHERE user_id = ? AND item_id = ?"
        }
        (Dialect::Sqlite, false) => {
            "UPDATE user_item_data SET played = 0, updated_at = ? \
             WHERE user_id = ? AND item_id = ?"
        }
        (Dialect::Mysql, true) => {
            "UPDATE user_item_data \
             SET played = 1, last_played_date = NOW(6), updated_at = NOW(6) \
             WHERE user_id = ? AND item_id = ?"
        }
        (Dialect::Mysql, false) => {
            "UPDATE user_item_data SET played = 0, updated_at = NOW(6) \
             WHERE user_id = ? AND item_id = ?"
        }
        (Dialect::Postgres, true) => {
            "UPDATE user_item_data \
             SET played = TRUE, last_played_date = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
             WHERE user_id = $1 AND item_id = $2"
        }
        (Dialect::Postgres, false) => {
            "UPDATE user_item_data SET played = FALSE, updated_at = CURRENT_TIMESTAMP \
             WHERE user_id = $1 AND item_id = $2"
        }
    }
}

/// 读取 user_item_data 的 SELECT：PG 布尔转 0/1、MySQL 日期转文本，NULL 仍为 NULL。
fn select_user_data_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "SELECT played, play_count, playback_position_ticks, last_played_date, is_favorite \
             FROM user_item_data WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Mysql => {
            "SELECT CAST(played AS SIGNED) AS played, play_count, playback_position_ticks, \
                    DATE_FORMAT(last_played_date, '%Y-%m-%dT%H:%i:%s.%fZ') AS last_played_date, \
                    CAST(is_favorite AS SIGNED) AS is_favorite \
             FROM user_item_data WHERE user_id = ? AND item_id = ?"
        }
        Dialect::Postgres => {
            "SELECT CASE WHEN played THEN 1 ELSE 0 END AS played, play_count, \
                    playback_position_ticks, \
                    CAST(last_played_date AS TEXT) AS last_played_date, \
                    CASE WHEN is_favorite THEN 1 ELSE 0 END AS is_favorite \
             FROM user_item_data WHERE user_id = $1 AND item_id = $2"
        }
    }
}

/// UPSERT user_item_data 空行（三方言分别用原生冲突忽略语句）。
async fn upsert_user_item_data(db: &Db, user_id: i64, item_id: i64) -> Result<()> {
    match db.dialect() {
        Dialect::Sqlite => {
            let now = emrs_core::emby::format_time_now();
            sqlx::query(insert_row_sql(Dialect::Sqlite))
                .bind(user_id)
                .bind(item_id)
                .bind(&now)
                .bind(&now)
                .execute(db.pool())
                .await
                .context("insert user_item_data")?;
        }
        Dialect::Mysql | Dialect::Postgres => {
            sqlx::query(insert_row_sql(db.dialect()))
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("insert user_item_data")?;
        }
    }
    Ok(())
}

/// 记录播放进度（upsert）。
///
/// `item_id` 为目标 item.id（movie/series/episode 统一粒度）。
/// `play_ms` → `playback_position_ticks`（× 10000，饱和乘法防溢出）；`is_complete` → `played`。
/// `play_count` 由开播上报（[`mark_started`]）递增，此处不再 +1。
/// 每次合法进度都会刷新 `last_played_date` 与 `updated_at`（实际播放时间）。
pub async fn upsert_progress(
    db: &Db,
    user_id: i64,
    item_id: i64,
    play_ms: i64,
    is_complete: bool,
) -> Result<()> {
    let position_ticks = play_ms.saturating_mul(10_000);

    upsert_user_item_data(db, user_id, item_id).await?;

    let sql = progress_update_sql(db.dialect());
    match db.dialect() {
        Dialect::Sqlite => {
            let now = emrs_core::emby::format_time_now();
            sqlx::query(sql)
                .bind(position_ticks)
                .bind(is_complete as i64)
                .bind(&now)
                .bind(&now)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("upsert_progress")?;
        }
        Dialect::Mysql => {
            sqlx::query(sql)
                .bind(position_ticks)
                .bind(is_complete as i64)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("upsert_progress")?;
        }
        Dialect::Postgres => {
            sqlx::query(sql)
                .bind(position_ticks)
                .bind(is_complete)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("upsert_progress")?;
        }
    }
    Ok(())
}

/// 记录开始播放（upsert）：`play_count` +1。
///
/// 每次开播（`POST /Sessions/Playing`）递增播放次数，作为 Resume 的
/// "看过/正在看" 标记。新用户首播会先插入一行（play_count 0 → 1）。
/// 同时刷新 `last_played_date` 与 `updated_at`，续播排序以实际播放活动时间为准。
pub async fn mark_started(db: &Db, user_id: i64, item_id: i64) -> Result<()> {
    upsert_user_item_data(db, user_id, item_id).await?;

    let sql = started_update_sql(db.dialect());
    match db.dialect() {
        Dialect::Sqlite => {
            let now = emrs_core::emby::format_time_now();
            sqlx::query(sql)
                .bind(&now)
                .bind(&now)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("mark_started")?;
        }
        Dialect::Mysql | Dialect::Postgres => {
            sqlx::query(sql)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("mark_started")?;
        }
    }
    Ok(())
}

/// 标记收藏（upsert, 三方言兼容）。
///
/// 新表 `user_item_data` 统一到 `item_id` 粒度，不再区分 video_list/season/episode。
/// 只改 `is_favorite`，不触碰 `updated_at` / `last_played_date`：收藏切换不是播放活动，
/// 不能改变续播排序（包括 `last_played_date` 为空的历史记录）。
pub async fn toggle_favorite(db: &Db, user_id: i64, item_id: i64, favorite: bool) -> Result<()> {
    upsert_user_item_data(db, user_id, item_id).await?;

    let sql = favorite_update_sql(db.dialect());
    let result = match db.dialect() {
        Dialect::Sqlite | Dialect::Mysql => {
            sqlx::query(sql)
                .bind(favorite as i64)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
        }
        Dialect::Postgres => {
            sqlx::query(sql)
                .bind(favorite)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
        }
    };
    result.context("toggle_favorite")?;
    Ok(())
}

/// 标记已看 / 未看。
///
/// `played=true` → `played=1`，`last_played_date` = now。
/// `played=false` → `played=0`，`play_count` 不变（播放次数只由开播递增）。
pub async fn mark_played(db: &Db, user_id: i64, item_id: i64, played: bool) -> Result<()> {
    upsert_user_item_data(db, user_id, item_id).await?;

    let sql = played_update_sql(db.dialect(), played);
    match (db.dialect(), played) {
        // 标记已看：played=1（不动 play_count，播放次数由开播上报递增）
        (Dialect::Sqlite, true) => {
            let now = emrs_core::emby::format_time_now();
            sqlx::query(sql)
                .bind(&now)
                .bind(&now)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("mark_played")?;
        }
        // 标记未看：played=0，不动 last_played_date
        (Dialect::Sqlite, false) => {
            let now = emrs_core::emby::format_time_now();
            sqlx::query(sql)
                .bind(&now)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("mark_played")?;
        }
        (Dialect::Mysql | Dialect::Postgres, _) => {
            sqlx::query(sql)
                .bind(user_id)
                .bind(item_id)
                .execute(db.pool())
                .await
                .context("mark_played")?;
        }
    }
    Ok(())
}

/// 读取 user_item_data 行（无记录返回 None）。
///
/// 收藏 / 已看端点写操作后回读实际字段，供响应体返回真实 UserData。
/// PG 的 `BOOLEAN` / 时间戳列在 SQL 里先投影成 0/1 整数与文本，保持返回值形状不变。
pub async fn get_user_data(
    db: &Db,
    user_id: i64,
    item_id: i64,
) -> Result<Option<super::UserItemData>> {
    let row = sqlx::query_as::<_, super::UserItemData>(select_user_data_sql(db.dialect()))
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(db.pool())
        .await
        .context("get user_data")?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_sql_uses_native_conflict_handling() {
        let sqlite = insert_row_sql(Dialect::Sqlite);
        assert!(sqlite.contains("ON CONFLICT (user_id, item_id) DO NOTHING"));
        assert!(!sqlite.contains("INSERT OR IGNORE") && !sqlite.contains('$'));
        let mysql = insert_row_sql(Dialect::Mysql);
        assert!(mysql.contains("ON DUPLICATE KEY UPDATE user_id = user_id"));
        assert!(!mysql.contains("INSERT IGNORE") && !mysql.contains('$'));
        let pg = insert_row_sql(Dialect::Postgres);
        assert!(pg.contains("ON CONFLICT (user_id, item_id) DO NOTHING"));
        assert!(pg.contains("$1") && pg.contains("$2") && !pg.contains('?'));
    }

    #[test]
    fn update_sql_matches_dialect_timestamp_and_boolean_style() {
        assert!(progress_update_sql(Dialect::Sqlite).contains("last_played_date = ?"));
        assert!(progress_update_sql(Dialect::Mysql).contains("NOW(6)"));
        assert!(progress_update_sql(Dialect::Postgres).contains("CURRENT_TIMESTAMP"));
        assert!(started_update_sql(Dialect::Mysql).contains("NOW(6)"));
        assert!(started_update_sql(Dialect::Postgres).contains("$1"));
        assert!(played_update_sql(Dialect::Postgres, true).contains("played = TRUE"));
        assert!(played_update_sql(Dialect::Postgres, false).contains("played = FALSE"));
        assert!(played_update_sql(Dialect::Sqlite, true).contains("played = 1"));
        assert!(played_update_sql(Dialect::Mysql, false).contains("played = 0"));
    }

    #[test]
    fn select_sql_projects_pg_bool_and_mysql_datetime_as_text() {
        let pg = select_user_data_sql(Dialect::Postgres);
        assert!(pg.contains("CASE WHEN played THEN 1 ELSE 0 END"));
        assert!(pg.contains("CASE WHEN is_favorite THEN 1 ELSE 0 END"));
        assert!(pg.contains("CAST(last_played_date AS TEXT)"));
        assert!(pg.contains("$1") && !pg.contains('?'));
        let mysql = select_user_data_sql(Dialect::Mysql);
        assert!(mysql.contains("CAST(played AS SIGNED)"));
        assert!(mysql.contains("DATE_FORMAT(last_played_date"));
        assert!(mysql.contains("CAST(is_favorite AS SIGNED)"));
        assert!(!select_user_data_sql(Dialect::Sqlite).contains("CASE"));
    }
}

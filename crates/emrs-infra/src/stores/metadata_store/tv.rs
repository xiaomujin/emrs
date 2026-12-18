//! 剧集刮削元数据写入：季/集文本同步、演职员挂载所需的行定位与虚拟季写入。
//!
//! 只做单条纯数据库读写，不在任何函数内持有事务或发起网络请求；调用方在
//! 每条上游请求前后自行复核写租约。返回的季/集/虚拟季 ID 均来自本次真实查询或
//! INSERT 写入结果，不回查全表最大 ID。

use anyhow::{Context, Result};

use crate::db::Db;
use crate::stores::insert;

/// 写入已有本地季行的 TMDB 季元数据。
///
/// 各可空字段为 `None` 时通过 `COALESCE` 保留原值，不覆盖已有标题、简介、日期或评分。
#[derive(Debug, Clone, Copy)]
pub struct SeasonMetadata<'a> {
    /// 季名；空串应在调用方过滤为 `None`。
    pub name: Option<&'a str>,
    /// 季简介。
    pub overview: Option<&'a str>,
    /// 首播日期。
    pub air_date: Option<&'a str>,
    /// 社区评分。
    pub vote_average: Option<f64>,
}

/// 写入单集文本元数据。
///
/// 所有文本字段按 TMDB 优先级用 `COALESCE` 落库；`None` 保留本地已有值。
#[derive(Debug, Clone, Copy)]
pub struct EpisodeMetadata<'a> {
    /// 单集标题（调用方已过滤空标题）。
    pub title: &'a str,
    /// 简介。
    pub overview: Option<&'a str>,
    /// 播出日期。
    pub air_date: Option<&'a str>,
    /// 时长（秒）。
    pub runtime_secs: Option<i64>,
    /// 社区评分。
    pub vote_average: Option<f64>,
}

/// 将 TMDB 季元数据写入本地已有季行，返回该季的真实 `item.id`。
///
/// 只按 `(parent_id, type='season', season_number)` 定位，不创建季；本地没有对应季
/// 时返回 `None`，不把未更新视为失败。
///
/// # Errors
///
/// 更新季行或查询季条目失败时返回错误。
pub async fn save_season_metadata(
    db: &Db,
    series_item_id: i64,
    season_number: i64,
    data: &SeasonMetadata<'_>,
    now: &str,
) -> Result<Option<i64>> {
    sqlx::query(
        "UPDATE item SET title = COALESCE(?, title), \
         description = COALESCE(?, description), \
         date_air = COALESCE(?, date_air), \
         community_rating = COALESCE(?, community_rating), updated_at = ? \
         WHERE parent_id = ? AND type = 'season' AND season_number = ?",
    )
    .bind(data.name)
    .bind(data.overview)
    .bind(data.air_date)
    .bind(data.vote_average)
    .bind(now)
    .bind(series_item_id)
    .bind(season_number)
    .execute(db.pool())
    .await
    .context("写入季元数据失败")?;

    sqlx::query_scalar(
        "SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
         AND season_number = ? LIMIT 1",
    )
    .bind(series_item_id)
    .bind(season_number)
    .fetch_optional(db.pool())
    .await
    .context("查询季条目失败")
}

/// 取同一季同一集号本地 ID 最大的一行，供挂剧照与演职员使用。
///
/// 同一集可有多个媒体源，沿用旧行为取 `id DESC` 的首行；没有本地集时返回 `None`。
///
/// # Errors
///
/// 查询 `item` 失败时返回错误。
pub async fn latest_episode_id(
    db: &Db,
    series_item_id: i64,
    season_number: i64,
    episode_number: i64,
) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM item WHERE parent_id IN \
         (SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
           AND season_number = ?) \
         AND type = 'episode' AND episode_number = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(series_item_id)
    .bind(season_number)
    .bind(episode_number)
    .fetch_optional(db.pool())
    .await
    .context("查询本地单集失败")
}

/// 把 TMDB 单集元数据写入该季同集号的本地单集行，返回受影响行数。
///
/// 同一集号可对应多个来源行，UPDATE 命中全部行；没有本地单集时返回 0。
///
/// # Errors
///
/// 更新 `item` 失败时返回错误。
pub async fn save_episode_metadata(
    db: &Db,
    series_item_id: i64,
    season_number: i64,
    episode_number: i64,
    data: &EpisodeMetadata<'_>,
    now: &str,
) -> Result<u64> {
    let done = sqlx::query(
        "UPDATE item SET title = COALESCE(?, title), \
         description = COALESCE(?, description), date_air = COALESCE(?, date_air), \
         runtime = COALESCE(?, runtime), \
         community_rating = COALESCE(?, community_rating), \
         updated_at = ? \
         WHERE parent_id IN \
           (SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
             AND season_number = ?) \
         AND type = 'episode' AND episode_number = ?",
    )
    .bind(data.title)
    .bind(data.overview)
    .bind(data.air_date)
    .bind(data.runtime_secs)
    .bind(data.vote_average)
    .bind(now)
    .bind(series_item_id)
    .bind(season_number)
    .bind(episode_number)
    .execute(db.pool())
    .await
    .context("更新单集元数据失败")?;
    Ok(done.rows_affected())
}

/// 读取剧集的 `item.tmdb_id`；不存在、非剧集或未设置时返回 `None`。
///
/// # Errors
///
/// 查询 `item` 失败时返回错误。
pub async fn series_tmdb_id(db: &Db, series_id: i64) -> Result<Option<String>> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT tmdb_id FROM item WHERE id = ? AND type = 'series'")
            .bind(series_id)
            .fetch_optional(db.pool())
            .await
            .context("查询剧集 TMDB ID 失败")?;
    Ok(row.flatten())
}

/// 读取剧集所属媒体库 ID；剧集不存在或缺少库归属时返回错误。
///
/// # Errors
///
/// 查询失败、剧集不存在或没有 `library_id` 时返回错误。
pub async fn series_library_id(db: &Db, series_id: i64) -> Result<i64> {
    let row: Option<i64> = sqlx::query_scalar("SELECT library_id FROM item WHERE id = ?")
        .bind(series_id)
        .fetch_optional(db.pool())
        .await
        .context("查询剧集所属媒体库失败")?;
    row.with_context(|| format!("series 不存在或缺少 library_id: {series_id}"))
}

/// 查找剧集下指定季号的本地季 ID；没有对应季时返回 `None`。
///
/// # Errors
///
/// 查询 `item` 失败时返回错误。
pub async fn find_season_id(db: &Db, series_id: i64, season_number: i64) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
         AND season_number = ? LIMIT 1",
    )
    .bind(series_id)
    .bind(season_number)
    .fetch_optional(db.pool())
    .await
    .context("查询剧集季条目失败")
}

/// 插入缺失的虚拟季并返回本次真实的新增 `item.id`。
///
/// SQLite/PostgreSQL 使用同一 INSERT 的 `RETURNING id`，MySQL 读取写入结果的
/// `last_insert_id()`；插入失败不会回查最大 ID 或挂到其它行上。
///
/// # Errors
///
/// INSERT 执行失败、未返回正数 ID 时返回错误。
pub async fn insert_virtual_season(
    db: &Db,
    series_id: i64,
    library_id: i64,
    season_number: i64,
    title: &str,
    now: &str,
) -> Result<i64> {
    insert::insert_returning_id(
        db.pool(),
        db.dialect(),
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         season_number, is_virtual, created_at, updated_at) \
         VALUES ('season', $1, $2, 'scraped', $3, $4, TRUE, $5, $6) RETURNING id",
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         season_number, is_virtual, created_at, updated_at) \
         VALUES ('season', ?, ?, 'scraped', ?, ?, TRUE, ?, ?)",
        |q| {
            q.bind(series_id)
                .bind(library_id)
                .bind(title)
                .bind(season_number)
                .bind(now)
                .bind(now)
        },
    )
    .await
    .context("插入虚拟季 item 失败")
}

/// 读取某季本地已有单集的集号列表（真实与虚拟行都计入）。
///
/// # Errors
///
/// 查询 `item` 失败时返回错误。
pub async fn existing_episode_numbers(db: &Db, season_item_id: i64) -> Result<Vec<i64>> {
    sqlx::query_scalar("SELECT episode_number FROM item WHERE parent_id = ? AND type = 'episode'")
        .bind(season_item_id)
        .fetch_all(db.pool())
        .await
        .context("查询本地季已有集号失败")
}

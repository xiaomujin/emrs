//! item 多态查询：Items / Resume / Latest / NextUp / Seasons / Episodes / Favorites。
//!
//! 新表 `item` 以 `type`（movie/series/season/episode）+ `parent_id` 自引用统一
//! 旧 `video_list` / `video_season` / `video_episode` 三表；用户数据统一到
//! `user_item_data`（`played` / `play_count` / `playback_position_ticks` /
//! `is_favorite`）。所有 SQL 输出 [`super::ItemRow`]，路由层 `item_to_json` 不变。

use anyhow::{Context, Result};
use emrs_core::query::{ItemQuery, ItemType, normalize_limit, normalize_start};

use super::{ItemRow, ItemsResult, ResumeEntry, ResumeResult};
use crate::db::{Db, Dialect};

use std::collections::HashMap;

mod catalog;
pub use catalog::query_items;

// ---------------------------------------------------------------------------
// scrape 状态机：item.scrape_status / scrape_attempts 写路径的唯一属主（I1）。
// 由 importer 的 Scrape 阶段与 Pipeline 崩溃恢复调用；语义与迁移前逐字一致。
// ---------------------------------------------------------------------------

/// [`claim_pending_scrape`] 的行类型：待刮削条目 + 当前尝试次数（裁定 C10 命名化）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PendingScrapeRow {
    pub id: i64,
    pub title: String,
    /// DB 小写类型（movie/series）。
    pub item_type: String,
    pub date_air: Option<String>,
    pub tmdb_id: Option<String>,
    /// 已尝试次数（NULL 视为 0）。
    pub attempts: i64,
}

/// 领取一批待刮削条目（series 优先于 movie；子级从不入队），带当前尝试次数。
/// 读取失败时记录错误并返回空批（状态写入失败的可见性由条件迁移函数保证）。
pub async fn claim_pending_scrape(db: &Db, batch: i64) -> Vec<PendingScrapeRow> {
    sqlx::query_as::<_, PendingScrapeRow>(
        "SELECT id, title, type AS item_type, date_air, tmdb_id, \
         COALESCE(scrape_attempts, 0) AS attempts FROM item \
         WHERE scrape_status = 'pending' \
         AND type IN ('movie', 'series') \
         ORDER BY CASE type WHEN 'series' THEN 0 ELSE 1 END, id LIMIT ?",
    )
    .bind(batch)
    .fetch_all(db.pool())
    .await
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "领取待刮削条目失败");
        Vec::new()
    })
}

/// 把 series 的直属 season 与其下 episode 批量置为给定状态（两级，方言安全子查询）。
/// 任一语句失败即返回错误，由调用方记录（状态写入失败需可观测）。
pub async fn cascade_scrape_status(db: &Db, series_id: i64, status: &str) -> Result<()> {
    let now = emrs_core::emby::format_time_now();
    sqlx::query(
        "UPDATE item SET scrape_status = ?, updated_at = ? WHERE parent_id = ? AND type = 'season'",
    )
    .bind(status)
    .bind(&now)
    .bind(series_id)
    .execute(db.pool())
    .await
    .context("级联剧集下季状态失败")?;
    sqlx::query(
        "UPDATE item SET scrape_status = ?, updated_at = ? \
         WHERE type = 'episode' AND parent_id IN \
         (SELECT id FROM item WHERE parent_id = ? AND type = 'season')",
    )
    .bind(status)
    .bind(&now)
    .bind(series_id)
    .execute(db.pool())
    .await
    .context("级联剧集下集状态失败")?;
    Ok(())
}

/// 崩溃恢复：把残留 `scraping` 全部复位为 `pending`，返回受影响行数。
pub async fn reset_stale_scraping(db: &Db) -> Result<u64> {
    let r =
        sqlx::query("UPDATE item SET scrape_status = 'pending' WHERE scrape_status = 'scraping'")
            .execute(db.pool())
            .await?;
    Ok(r.rows_affected())
}

// ---------------------------------------------------------------------------
// item 链接表写路径（item_genre / item_people / item_studio / item_tag）。
// 重复关联跳过，其它数据库错误返回 `Err`（不再静默忽略）。
// ---------------------------------------------------------------------------

/// 重抓前清空某 item 的既有 people 关联（失败向上传播，与原 `?` 语义一致）。
pub async fn clear_item_people(db: &Db, item_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM item_people WHERE item_id = ?")
        .bind(item_id)
        .execute(db.pool())
        .await?;
    Ok(())
}

/// `item_genre` 关联插入 SQL：三方言都只忽略主键重复，不吞其它约束/数据错误。
fn link_genre_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "INSERT INTO item_genre (item_id, genre_id) VALUES (?, ?) \
             ON CONFLICT (item_id, genre_id) DO NOTHING"
        }
        Dialect::Mysql => {
            "INSERT INTO item_genre (item_id, genre_id) VALUES (?, ?) \
             ON DUPLICATE KEY UPDATE item_id = item_id"
        }
        Dialect::Postgres => {
            "INSERT INTO item_genre (item_id, genre_id) VALUES ($1, $2) \
             ON CONFLICT (item_id, genre_id) DO NOTHING"
        }
    }
}

/// `item_studio` 关联插入 SQL：重复主键跳过且不改写旧 `sort_order`。
fn link_studio_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "INSERT INTO item_studio (item_id, studio_id, sort_order) VALUES (?, ?, ?) \
             ON CONFLICT (item_id, studio_id) DO NOTHING"
        }
        Dialect::Mysql => {
            "INSERT INTO item_studio (item_id, studio_id, sort_order) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE item_id = item_id"
        }
        Dialect::Postgres => {
            "INSERT INTO item_studio (item_id, studio_id, sort_order) VALUES ($1, $2, $3) \
             ON CONFLICT (item_id, studio_id) DO NOTHING"
        }
    }
}

/// `item_tag` 关联插入 SQL：重复主键跳过且不改写旧 `sort_order`。
fn link_tag_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "INSERT INTO item_tag (item_id, tag_id, sort_order) VALUES (?, ?, ?) \
             ON CONFLICT (item_id, tag_id) DO NOTHING"
        }
        Dialect::Mysql => {
            "INSERT INTO item_tag (item_id, tag_id, sort_order) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE item_id = item_id"
        }
        Dialect::Postgres => {
            "INSERT INTO item_tag (item_id, tag_id, sort_order) VALUES ($1, $2, $3) \
             ON CONFLICT (item_id, tag_id) DO NOTHING"
        }
    }
}

/// `item_people` 关联插入 SQL：主键 `(item_id, people_id, role)` 重复时跳过且不改旧角色名/排序。
fn link_person_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => {
            "INSERT INTO item_people \
             (item_id, people_id, role, character_name, sort_order) VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (item_id, people_id, role) DO NOTHING"
        }
        Dialect::Mysql => {
            "INSERT INTO item_people \
             (item_id, people_id, role, character_name, sort_order) VALUES (?, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE item_id = item_id"
        }
        Dialect::Postgres => {
            "INSERT INTO item_people \
             (item_id, people_id, role, character_name, sort_order) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (item_id, people_id, role) DO NOTHING"
        }
    }
}

/// 幂等关联 item → genre（重复主键跳过，其它错误返回）。
///
/// 冲突处理按方言显式选择：SQLite/PostgreSQL 用
/// `INSERT ... ON CONFLICT (item_id, genre_id) DO NOTHING`，MySQL 用
/// `ON DUPLICATE KEY UPDATE item_id = item_id`（无副作用），均不会吞掉 CHECK 等其它错误。
///
/// # Errors
///
/// 数据库执行失败时返回错误（重复关联仍按旧语义跳过）。
pub async fn link_genre(db: &Db, item_id: i64, genre_id: i64) -> Result<()> {
    sqlx::query(link_genre_sql(db.dialect()))
        .bind(item_id)
        .bind(genre_id)
        .execute(db.pool())
        .await
        .context("link genre")?;
    Ok(())
}

/// 幂等关联 item → studio（带排序；重复主键跳过，不覆盖旧 `sort_order`）。
///
/// 冲突处理按方言显式选择：SQLite/PostgreSQL 用
/// `INSERT ... ON CONFLICT (item_id, studio_id) DO NOTHING`，MySQL 用
/// `ON DUPLICATE KEY UPDATE item_id = item_id`（无副作用，不覆盖旧 `sort_order`）。
///
/// # Errors
///
/// 数据库执行失败时返回错误（重复关联仍按旧语义跳过）。
pub async fn link_studio(db: &Db, item_id: i64, studio_id: i64, sort_order: i64) -> Result<()> {
    sqlx::query(link_studio_sql(db.dialect()))
        .bind(item_id)
        .bind(studio_id)
        .bind(sort_order)
        .execute(db.pool())
        .await
        .context("link studio")?;
    Ok(())
}

/// 幂等关联 item → tag（带排序；重复主键跳过，不覆盖旧 `sort_order`）。
///
/// 冲突处理按方言显式选择：SQLite/PostgreSQL 用
/// `INSERT ... ON CONFLICT (item_id, tag_id) DO NOTHING`，MySQL 用
/// `ON DUPLICATE KEY UPDATE item_id = item_id`（无副作用，不覆盖旧 `sort_order`）。
///
/// # Errors
///
/// 数据库执行失败时返回错误（重复关联仍按旧语义跳过）。
pub async fn link_tag(db: &Db, item_id: i64, tag_id: i64, sort_order: i64) -> Result<()> {
    sqlx::query(link_tag_sql(db.dialect()))
        .bind(item_id)
        .bind(tag_id)
        .bind(sort_order)
        .execute(db.pool())
        .await
        .context("link tag")?;
    Ok(())
}

/// 幂等关联 item → person。`role` / `character_name` 由调用方决定（cast：role="Actor"、
/// character=角色名；crew：role=映射角色、character=None）。
///
/// 主键 `(item_id, people_id, role)` 冲突时跳过，不覆盖旧角色名与排序。
/// 冲突处理按方言显式选择：SQLite/PostgreSQL 用
/// `INSERT ... ON CONFLICT (item_id, people_id, role) DO NOTHING`，MySQL 用
/// `ON DUPLICATE KEY UPDATE item_id = item_id`（无副作用，不覆盖旧角色名/排序）。
///
/// # Errors
///
/// 数据库执行失败时返回错误（重复关联仍按旧语义跳过）。
pub async fn link_person(
    db: &Db,
    item_id: i64,
    people_id: i64,
    role: &str,
    character: Option<&str>,
    sort_order: i64,
) -> Result<()> {
    sqlx::query(link_person_sql(db.dialect()))
        .bind(item_id)
        .bind(people_id)
        .bind(role)
        .bind(character)
        .bind(sort_order)
        .execute(db.pool())
        .await
        .context("link person")?;
    Ok(())
}

/// Movie/Series 列（无 media_source JOIN，folder 项不带媒体源）。
const FOLDER_COLS: &str = "i.id, i.library_id AS library_id, \
    CASE i.type WHEN 'movie' THEN 'Movie' WHEN 'series' THEN 'Series' \
                WHEN 'season' THEN 'Season' WHEN 'episode' THEN 'Episode' \
                ELSE i.type END AS item_type, \
    i.title, i.description, i.date_air, i.created_at, i.updated_at, \
    NULL AS container, NULL AS file_second, \
    NULL AS uuid, NULL AS name, NULL AS path_type, NULL AS path_url, \
    COALESCE(uid.playback_position_ticks, 0) / 10000 AS play_ms, \
    CASE WHEN uid.played THEN 1 ELSE 0 END AS is_complete, \
    COALESCE(uid.play_count, 0) AS play_count, \
    CASE WHEN uid.is_favorite THEN 1 ELSE 0 END AS is_favorite, \
    i.season_number, i.episode_number, \
    i.is_virtual AS is_virtual, \
    NULL AS series_id, NULL AS series_name, NULL AS season_id, NULL AS season_name, \
    i.tmdb_id, i.imdb_id, i.tvdb_id, \
    i.community_rating, i.official_rating, i.tagline, i.sort_title, \
    i.end_date, i.status, i.production_year";

/// Season 列（`list_seasons` 专用）：folder 形状 + series JOIN 回溯，无 media_source。
/// `title` / `season_name` 用 `COALESCE(i.title, 'Season N')` 兜底；UserData 字段恒 0
/// （季文件夹无自身播放数据，未播数由 `child_counts_batch` 单独算）。
const SEASON_COLS: &str = "i.id, i.library_id AS library_id, 'Season' AS item_type, \
    COALESCE(i.title, 'Season ' || CAST(i.season_number AS TEXT)) AS title, \
    i.description, i.date_air, i.created_at, i.updated_at, \
    NULL AS container, NULL AS file_second, \
    NULL AS uuid, NULL AS name, NULL AS path_type, NULL AS path_url, \
    0 AS play_ms, 0 AS is_complete, 0 AS play_count, 0 AS is_favorite, \
    i.season_number, NULL AS episode_number, \
    i.is_virtual AS is_virtual, \
    series_item.id AS series_id, series_item.title AS series_name, \
    NULL AS season_id, COALESCE(i.title, 'Season ' || CAST(i.season_number AS TEXT)) AS season_name, \
    i.tmdb_id, i.imdb_id, i.tvdb_id, \
    i.community_rating, i.official_rating, i.tagline, i.sort_title, \
    i.end_date, i.status, i.production_year";

/// 查询单个 Item 详情（Movie/Series，folder 项，含用户数据）。
pub async fn get_item(db: &Db, id: i64, user_id: i64) -> Result<Option<ItemRow>> {
    let item = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.id = ? LIMIT 1"
    ))
    .bind(user_id)
    .bind(id)
    .fetch_optional(db.pool())
    .await
    .context("get item by id")?;
    Ok(item)
}

/// 查询 item 的 DB `type`（movie/series/season/episode）；不存在或已删返回 None。
/// 路由层拿纯数字 ItemId 后据此分派类型特化查询。
pub async fn get_item_type(db: &Db, id: i64) -> Result<Option<String>> {
    let ty: Option<String> = sqlx::query_scalar("SELECT type FROM item WHERE id = ? LIMIT 1")
        .bind(id)
        .fetch_optional(db.pool())
        .await
        .context("get item type")?;
    Ok(ty)
}

/// item 是否存在且未删除（存在性校验）。
///
/// `user_item_data` 无 item_id 外键，写操作前用它确认 id 有效，避免悬空行。
/// 用 `SELECT 1` 只做存在性探测，不取列、不分配 String（比 `get_item_type` 轻量）。
pub async fn item_exists(db: &Db, id: i64) -> Result<bool> {
    let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM item WHERE id = ? LIMIT 1")
        .bind(id)
        .fetch_optional(db.pool())
        .await
        .context("item exists")?;
    Ok(row.is_some())
}

/// 查询单个 Season 行（含所属剧集信息与收藏状态）。
pub async fn get_season(db: &Db, season_id: i64, user_id: i64) -> Result<Option<ItemRow>> {
    let item = sqlx::query_as::<_, ItemRow>(
        "SELECT i.id, i.library_id AS library_id, 'Season' AS item_type, \
                COALESCE(i.title, 'Season ' || CAST(i.season_number AS TEXT)) AS title, \
                i.description, i.date_air, i.created_at, i.updated_at, \
                NULL AS container, NULL AS file_second, \
                NULL AS uuid, NULL AS name, NULL AS path_type, NULL AS path_url, \
                0 AS play_ms, \
                CASE WHEN uid.played THEN 1 ELSE 0 END AS is_complete, \
                COALESCE(uid.play_count, 0) AS play_count, \
                CASE WHEN uid.is_favorite THEN 1 ELSE 0 END AS is_favorite, \
                i.season_number, NULL AS episode_number, \
                i.is_virtual AS is_virtual, \
                series_item.id AS series_id, series_item.title AS series_name, \
                NULL AS season_id, COALESCE(i.title, 'Season ' || CAST(i.season_number AS TEXT)) AS season_name, i.id AS parent_id, \
                i.tmdb_id, i.imdb_id, i.tvdb_id, \
                i.community_rating, i.official_rating, i.tagline, i.sort_title, \
                i.end_date, i.status, i.production_year \
         FROM item i \
         JOIN item series_item ON series_item.id = i.parent_id \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.id = ? AND i.type = 'season' LIMIT 1",
    )
    .bind(user_id)
    .bind(season_id)
    .fetch_optional(db.pool())
    .await
    .context("get season by id")?;
    Ok(item)
}

/// 查询单个 Episode 行（含剧集 / 季 / 媒体 / 播放信息）。
///
/// **拆 4 表 JOIN 为「两表取自身 + 应用层单表批取补全」**（见 [`assemble_item_rows`]）：
/// Q1 `item ⋈ user_item_data`（单集自身列 + 用户数据）→ 批取 media_source / season / series
/// 回填完整 `ItemRow`（供 `item_to_json` 详情序列化）。
pub async fn get_episode(db: &Db, episode_id: i64, user_id: i64) -> Result<Option<ItemRow>> {
    let mut rows = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.id = ? AND i.type = 'episode' LIMIT 1"
    ))
    .bind(user_id)
    .bind(episode_id)
    .fetch_all(db.pool())
    .await
    .context("get episode by id")?;
    assemble_item_rows(db, &mut rows).await?;
    Ok(rows.into_iter().next())
}

/// Resume / NextUp 分页前的轻量种子：代表集（或电影）id 与实际最后播放时间。
#[derive(Debug, Clone)]
struct SeedKey {
    id: i64,
    recency: String,
}

/// Resume 列表的 `ParentId` 过滤作用域。
#[derive(Clone, Copy)]
enum ResumeScope {
    All,
    /// `ParentId=l-{n}`：只留该库的条目。
    Library(i64),
    /// `ParentId=i-{seriesId}`：只留该剧的代表集。
    Series(i64),
    /// `ParentId=i-{seasonId}`：`ep.parent_id = season` 自然限定季，在该季内独立定 anchor + 选代表。
    Season(i64),
}

impl ResumeScope {
    /// 下推过滤要绑定的值（`All` 无值）。
    fn value(self) -> Option<i64> {
        match self {
            ResumeScope::All => None,
            ResumeScope::Library(v) | ResumeScope::Series(v) | ResumeScope::Season(v) => Some(v),
        }
    }
    /// 电影无 series / season → series / season 作用域下直接空。
    fn excludes_movies(self) -> bool {
        matches!(self, ResumeScope::Series(_) | ResumeScope::Season(_))
    }
}

/// 计算分页窗口 `(skip, take)`；负数归零，极大 start/limit 饱和处理不溢出。
fn page_window(total: usize, start: i64, limit: i64) -> (usize, usize) {
    let start = start.max(0);
    let limit = limit.max(0);
    let total_i = i64::try_from(total).unwrap_or(i64::MAX);
    if limit == 0 || start >= total_i {
        return (0, 0);
    }
    let end = start.saturating_add(limit).min(total_i);
    let skip = usize::try_from(start).unwrap_or(usize::MAX);
    let end = usize::try_from(end).unwrap_or(usize::MAX);
    (skip, end.saturating_sub(skip))
}

/// 查询 Resume 分页：`total` 是去重合并后的完整条数（分页前），空页也返回准确 total。
///
/// 最近播放时间统一取 `COALESCE(last_played_date, updated_at)`：旧行缺 last_played_date 时回退
/// updated_at；收藏只改 updated_at 不再影响选集/排序。SQL 先以窗口函数为每剧定 anchor 与首个可播
/// 代表集，只返回轻量 `(rep_id, recency)`；电影同样只取 `(id, recency)`。合并排序并按窗口切片后，
/// 才批取当页元数据。
pub async fn list_resume_page(
    db: &Db,
    user_id: i64,
    library_id: Option<i64>,
    parent_item: Option<i64>,
    limit: i64,
    start: i64,
) -> Result<ResumeResult> {
    let scope = match (library_id, parent_item) {
        (Some(l), None) => ResumeScope::Library(l),
        (None, Some(p)) => match get_item_type(db, p).await?.as_deref() {
            Some("series") => ResumeScope::Series(p),
            // 季下钻：在季内独立定 anchor；电影误用 ParentId 当父级时无集命中 → 空。
            Some("season") | Some("movie") => ResumeScope::Season(p),
            _ => {
                return Ok(ResumeResult {
                    items: Vec::new(),
                    total: 0,
                });
            }
        },
        _ => ResumeScope::All,
    };
    let mut seeds = series_rep_seeds(db, user_id, scope).await?;
    seeds.extend(resume_movie_seeds(db, user_id, scope).await?);
    let total = seeds.len();
    let total_i64 = i64::try_from(total).unwrap_or(i64::MAX);
    seeds.sort_by(|a, b| b.recency.cmp(&a.recency).then_with(|| b.id.cmp(&a.id)));
    let (skip, take) = page_window(total, start, limit);
    if take == 0 {
        return Ok(ResumeResult {
            items: Vec::new(),
            total: total_i64,
        });
    }
    let ids: Vec<i64> = seeds
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|s| s.id)
        .collect();
    let items = load_resume_entries(db, user_id, &ids).await?;
    Ok(ResumeResult {
        items,
        total: total_i64,
    })
}

/// 按范围选出每部在追剧的代表集（真实、anchor 后首个未看可播集），返回轻量 `(rep_id, recency)`。
///
/// anchor 取 `play_count > 0` 中 `COALESCE(last_played_date, updated_at)` 最大者（并列取集序较大、
/// id 较大），代表集取同季或更后季、集序 >= anchor 的第一个未看完且非虚拟的集。作用域（库 / 剧 / 季）
/// 同时下推到 anchor 与候选集；排序 `recency DESC, rep_id DESC` 与最终合并一致。
async fn series_rep_seeds(db: &Db, user_id: i64, scope: ResumeScope) -> Result<Vec<SeedKey>> {
    let (anchor_filter, rep_filter) = match scope {
        ResumeScope::All => ("", ""),
        ResumeScope::Library(_) => (" AND ep.library_id = ?", ""),
        ResumeScope::Series(_) => (" AND season_item.parent_id = ?", ""),
        ResumeScope::Season(_) => (" AND ep.parent_id = ?", " AND rep.parent_id = ?"),
    };
    let sql = format!(
        "WITH ranked AS ( \
           SELECT season_item.parent_id AS series_id, \
                  COALESCE(ep.season_number, -2147483648) AS anchor_season, \
                  COALESCE(ep.episode_number, -2147483648) AS anchor_episode, \
                  COALESCE(uid.last_played_date, uid.updated_at) AS recency, \
                  ROW_NUMBER() OVER ( \
                    PARTITION BY season_item.parent_id \
                    ORDER BY COALESCE(uid.last_played_date, uid.updated_at) DESC, \
                             COALESCE(ep.season_number, -2147483648) DESC, \
                             COALESCE(ep.episode_number, -2147483648) DESC, ep.id DESC \
                  ) AS rn \
           FROM item ep \
           JOIN item season_item ON season_item.id = ep.parent_id \
           JOIN user_item_data uid ON uid.item_id = ep.id AND uid.user_id = ? AND uid.play_count > 0 \
           WHERE ep.type = 'episode' AND ep.is_virtual = 0{anchor_filter} \
         ), \
         anchors AS (SELECT series_id, anchor_season, anchor_episode, recency FROM ranked WHERE rn = 1), \
         candidates AS ( \
           SELECT a.series_id, a.recency, rep.id AS rep_id, \
                  ROW_NUMBER() OVER ( \
                    PARTITION BY a.series_id \
                    ORDER BY COALESCE(rep.season_number, 2147483647) ASC, \
                             COALESCE(rep.episode_number, 2147483647) ASC, rep.id ASC \
                  ) AS rn \
           FROM anchors a \
           JOIN item season_item ON season_item.parent_id = a.series_id \
           JOIN item rep ON rep.parent_id = season_item.id AND rep.type = 'episode' AND rep.is_virtual = 0 \
           LEFT JOIN user_item_data uid ON uid.item_id = rep.id AND uid.user_id = ? \
           WHERE (COALESCE(rep.season_number, 2147483647) > a.anchor_season \
                  OR (COALESCE(rep.season_number, 2147483647) = a.anchor_season \
                      AND COALESCE(rep.episode_number, 2147483647) >= a.anchor_episode)) \
             AND (uid.id IS NULL OR uid.played = FALSE){rep_filter} \
         ) \
         SELECT rep_id, recency FROM candidates WHERE rn = 1 \
         ORDER BY recency DESC, rep_id DESC"
    );
    let mut q = sqlx::query_as::<_, (i64, String)>(&sql).bind(user_id);
    if let Some(v) = scope.value() {
        q = q.bind(v);
    }
    q = q.bind(user_id);
    if let ResumeScope::Season(s) = scope {
        q = q.bind(s);
    }
    let rows = q.fetch_all(db.pool()).await.context("resume series reps")?;
    Ok(rows
        .into_iter()
        .map(|(id, recency)| SeedKey { id, recency })
        .collect())
}

/// 按范围选出开播过且未看完的电影，返回轻量 `(id, recency)`；按 recency DESC, id DESC 稳定排序。
async fn resume_movie_seeds(db: &Db, user_id: i64, scope: ResumeScope) -> Result<Vec<SeedKey>> {
    if scope.excludes_movies() {
        return Ok(Vec::new());
    }
    let scope_sql = match scope {
        ResumeScope::Library(_) => " AND i.library_id = ?",
        _ => "",
    };
    let sql = format!(
        "SELECT i.id, COALESCE(uid.last_played_date, uid.updated_at) AS recency \
         FROM user_item_data uid JOIN item i ON i.id = uid.item_id \
         WHERE uid.user_id = ? AND uid.play_count > 0 AND uid.played = FALSE AND i.type = 'movie'{scope_sql} \
         ORDER BY recency DESC, i.id DESC"
    );
    let mut q = sqlx::query_as::<_, (i64, String)>(&sql).bind(user_id);
    if let ResumeScope::Library(lib) = scope {
        q = q.bind(lib);
    }
    let rows = q.fetch_all(db.pool()).await.context("resume movies")?;
    Ok(rows
        .into_iter()
        .map(|(id, recency)| SeedKey { id, recency })
        .collect())
}

/// 只为当页 id 批取 ItemRow（单次 IN + 组装），再映射为 ResumeEntry 并保持传入顺序。
async fn load_resume_entries(db: &Db, user_id: i64, ids: &[i64]) -> Result<Vec<ResumeEntry>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {FOLDER_COLS} FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.id IN ({placeholders})"
    );
    let mut q = sqlx::query_as::<_, ItemRow>(&sql).bind(user_id);
    for id in ids {
        q = q.bind(id);
    }
    let mut rows = q.fetch_all(db.pool()).await.context("resume page rows")?;
    assemble_item_rows(db, &mut rows).await?;
    let mut by_id: HashMap<i64, ResumeEntry> = rows
        .into_iter()
        .map(|r| (r.id, resume_entry_from_row(r)))
        .collect();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// 把已组装的完整 ItemRow 映射为 Resume 精简行。
fn resume_entry_from_row(r: ItemRow) -> ResumeEntry {
    ResumeEntry {
        id: r.id,
        item_type: r.item_type,
        title: r.title,
        created_at: r.created_at,
        play_ms: r.play_ms,
        is_complete: r.is_complete,
        play_count: r.play_count,
        is_favorite: r.is_favorite,
        file_second: r.file_second,
        production_year: r.production_year,
        date_air: r.date_air,
        season_number: r.season_number,
        episode_number: r.episode_number,
        series_id: r.series_id,
        series_name: r.series_name,
        season_id: r.season_id,
        season_name: r.season_name,
        tmdb_id: r.tmdb_id,
        imdb_id: r.imdb_id,
        tvdb_id: r.tvdb_id,
    }
}

/// [`fetch_parents_by_ids`] 的行类型（裁定 C10 命名化）。
#[derive(sqlx::FromRow)]
struct ParentRow {
    id: i64,
    title: String,
    parent_id: Option<i64>,
}

/// 按 id 批量取 item 的 `(title, parent_id)`（单表 `id IN (...)`）。
///
/// 供各端点做「季 → 剧」层级回溯：Q3 用它取季（`parent_id` = `series_id`），
/// Q4 用它取剧（`parent_id` 忽略）。空输入返回空 map。
async fn fetch_parents_by_ids(db: &Db, ids: &[i64]) -> Result<HashMap<i64, (String, Option<i64>)>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT id, title, parent_id FROM item WHERE id IN ({placeholders})");
    let mut q = sqlx::query_as::<_, ParentRow>(&sql);
    for id in ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(db.pool()).await.context("parents by id")?;
    for row in rows {
        out.insert(row.id, (row.title, row.parent_id));
    }
    Ok(out)
}

/// `media_source` 单表 `item_id IN (...)` 批取：一集多源取 id 最小首源（与旧 LEFT JOIN
/// 语义一致），回填胖 [`ItemRow`] 的媒体列。供 `list_active_sessions` / `get_episode` /
/// `list_favorites` / `list_episodes` 等重组完整 `ItemRow` 的端点复用。
///
/// `path_type` 复刻 `ITEM_COLS` 的 `CASE ms.protocol`（file→local / strm→strm）；
/// `path_url` = `COALESCE(path, remote_path)`。空输入返回空 map。
async fn fetch_media_batch(db: &Db, item_ids: &[i64]) -> Result<HashMap<i64, MediaCols>> {
    let mut out = HashMap::new();
    if item_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", item_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT item_id, \
                container, file_duration, uuid, name, \
                CASE protocol WHEN 'file' THEN 'local' WHEN 'strm' THEN 'strm' \
                              ELSE protocol END AS path_type, \
                COALESCE(path, remote_path) AS path_url \
         FROM media_source WHERE item_id IN ({placeholders}) ORDER BY item_id, id"
    );
    let mut q = sqlx::query_as::<_, MediaBatchRow>(&sql);
    for id in item_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(db.pool()).await.context("media batch")?;
    for r in rows {
        // 只保留首源（id 最小，已按 item_id, id 升序）。
        out.entry(r.item_id).or_insert(MediaCols {
            container: r.container,
            file_second: r.file_duration,
            uuid: r.uuid,
            name: r.name,
            path_type: r.path_type,
            path_url: r.path_url,
        });
    }
    Ok(out)
}

/// [`fetch_media_batch`] 的行类型（裁定 C10 命名化；列别名与迁移前 SQL 一致）。
#[derive(sqlx::FromRow)]
struct MediaBatchRow {
    item_id: i64,
    container: Option<String>,
    file_duration: Option<i64>,
    uuid: Option<String>,
    name: Option<String>,
    path_type: Option<String>,
    path_url: Option<String>,
}

/// [`fetch_media_batch`] 单行媒体列（回填 `ItemRow` 的 media_source 部分）。
struct MediaCols {
    container: Option<String>,
    file_second: Option<i64>,
    uuid: Option<String>,
    name: Option<String>,
    path_type: Option<String>,
    path_url: Option<String>,
}

/// 把一个基础 [`ItemRow`]（Q1 已填 item 自身列 + uid 用户数据 + `series_id`/`season_id` 待补，
/// `parent_id` 语义见参数）用媒体 / 季 / 剧三张批取 map 原地补全，复刻旧 `ITEM_COLS` 大 JOIN 的
/// 输出。层级：`ty == "episode"` → 父为季，季父为剧；`ty == "season"` → 父即剧，季自身补
/// `season_id`/`season_name`；其余（movie/series）无层级链。
///
/// `base_parent_id`：episode 的 `parent_id`(=season_id) / season 的 `parent_id`(=series_id)，
/// movie/series 传 `None`。`season_name` 对 season 用自身 `title`（对齐 `SEASON_COLS`）。
fn backfill_item_row(
    row: &mut ItemRow,
    parent_id: Option<i64>,
    media: &HashMap<i64, MediaCols>,
    season: &HashMap<i64, (String, Option<i64>)>,
    series: &HashMap<i64, (String, Option<i64>)>,
) {
    if let Some(m) = media.get(&row.id) {
        row.container = m.container.clone();
        row.file_second = m.file_second;
        row.uuid = m.uuid.clone();
        row.name = m.name.clone();
        row.path_type = m.path_type.clone();
        row.path_url = m.path_url.clone();
    }
    match row.item_type.as_str() {
        "Episode" => {
            let season_id = parent_id;
            let season_name = season_id.and_then(|sid| season.get(&sid));
            row.season_id = season_id;
            row.season_name = season_name.map(|(t, _)| t.clone());
            let series_id = season_name.and_then(|(_, parent)| *parent);
            row.series_id = series_id;
            row.series_name = series_id.and_then(|fid| series.get(&fid).map(|(t, _)| t.clone()));
        }
        "Season" => {
            // season.parent_id = series_id；season 自身即季。
            row.season_id = Some(row.id);
            row.season_name = Some(row.title.clone());
            row.series_id = parent_id;
            row.series_name = parent_id.and_then(|fid| series.get(&fid).map(|(t, _)| t.clone()));
        }
        _ => {}
    }
}

/// 把一批「仅含 item 自身列 + uid 用户数据」（媒体 / 季 / 剧列为 NULL）的胖 [`ItemRow`]
/// 原地补全为与旧 `ITEM_COLS` 大 JOIN 等价的完整行：**全走单表 `IN` 批取 + 应用层组装，
/// 杜绝 N+1，无一条 SQL 连表超过 2 张**。
///
/// 内部四次单表批取：`item`（自身 `parent_id`）→ `media_source` → `item`（季）→ `item`（剧）。
/// 层级：Episode 父=季、季父=剧；Season 父=剧；Movie/Series 无链。
async fn assemble_item_rows(db: &Db, rows: &mut [ItemRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let item_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();

    // 各 item 自身 parent_id（episode→season / season→series / movie→None）。
    let self_parents = fetch_parents_by_ids(db, &item_ids).await?;
    let parent_ids: Vec<Option<i64>> = rows
        .iter()
        .map(|r| self_parents.get(&r.id).and_then(|(_, pid)| *pid))
        .collect();

    let media = fetch_media_batch(db, &item_ids).await?;

    // 季：Episode 的 parent_id。
    let season_ids: Vec<i64> = {
        let mut v: Vec<i64> = rows
            .iter()
            .zip(&parent_ids)
            .filter(|(r, _)| r.item_type == "Episode")
            .filter_map(|(_, pid)| *pid)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let season = fetch_parents_by_ids(db, &season_ids).await?;

    // 剧：Episode 经季回溯的 series_id + Season 行的 parent(=series_id)。
    let series_ids: Vec<i64> = {
        let mut v: Vec<i64> = rows
            .iter()
            .zip(&parent_ids)
            .filter_map(|(r, pid)| match r.item_type.as_str() {
                "Episode" => pid
                    .and_then(|sid| season.get(&sid))
                    .and_then(|(_, series_id)| *series_id),
                "Season" => *pid,
                _ => None,
            })
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let series = fetch_parents_by_ids(db, &series_ids).await?;

    for (row, pid) in rows.iter_mut().zip(&parent_ids) {
        backfill_item_row(row, *pid, &media, &season, &series);
    }
    Ok(())
}

/// `/Sessions` 数据源：进行中播放（play_count>0 且未看完且已有进度）的 item。
/// 返回 [`ItemRow`]（含 play_ms），供会话列表展示 NowPlayingItem + PlaybackPositionTicks。
///
/// **拆 5 表 JOIN 为「两表筛选 + 应用层单表批取组装」**（见 [`assemble_item_rows`]，杜绝 N+1、
/// 无 SQL 连表超 2 张）：Q1 `item ⋈ user_item_data`（分页筛选 + item 自身列 + 用户数据，媒体 /
/// 季 / 剧列先留 NULL），再批取 media_source / season / series 补全完整 `ItemRow`。
pub async fn list_active_sessions(db: &Db, user_id: i64) -> Result<Vec<ItemRow>> {
    let mut rows = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE uid.play_count > 0 AND uid.played = FALSE \
           AND COALESCE(uid.playback_position_ticks, 0) > 0 \
           AND i.type IN ('movie', 'episode') \
         ORDER BY uid.updated_at DESC LIMIT 20"
    ))
    .bind(user_id)
    .fetch_all(db.pool())
    .await
    .context("list_active_sessions")?;
    assemble_item_rows(db, &mut rows).await?;
    Ok(rows)
}

/// 查询 Latest（最新入库）列表。
/// `library_id` 为 Some 时仅返回该库的最新条目（`ParentId=l-{n}` 过滤）。
pub async fn list_latest(
    db: &Db,
    user_id: i64,
    library_id: Option<i64>,
    limit: i64,
) -> Result<Vec<ItemRow>> {
    let lib_clause = if library_id.is_some() {
        " AND i.library_id = ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.type IN ('movie', 'series'){lib_clause} \
         ORDER BY i.created_at DESC LIMIT ?"
    );
    let mut q = sqlx::query_as::<_, ItemRow>(&sql).bind(user_id);
    if let Some(lib) = library_id {
        q = q.bind(lib);
    }
    let rows = q
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .context("list_latest")?;
    Ok(rows)
}

/// 查询 NextUp 分页：`total` 为分页前（每剧去重后）的总条数，空页仍保留准确 total。
///
/// 无 `series_id`：与 Resume 共用 [`series_rep_seeds`]（最近播放时间 `COALESCE(last_played_date,
/// updated_at)`），每剧一条代表集，按 recency DESC、id DESC 稳定排序后按窗口取当页并批取完整 ItemRow。
/// 有 `series_id`：只列正在看的季里 anchor 往后的未看完真实集（按集序），并返回同一候选集的 total。
pub async fn list_next_up_page(
    db: &Db,
    user_id: i64,
    series_id: Option<i64>,
    limit: i64,
    start: i64,
) -> Result<ItemsResult> {
    let start = start.max(0);
    let limit = limit.max(0);
    if let Some(sid) = series_id {
        return next_up_in_current_season(db, user_id, sid, limit, start).await;
    }
    let mut seeds = series_rep_seeds(db, user_id, ResumeScope::All).await?;
    let total = seeds.len();
    let total_i64 = i64::try_from(total).unwrap_or(i64::MAX);
    seeds.sort_by(|a, b| b.recency.cmp(&a.recency).then_with(|| b.id.cmp(&a.id)));
    let (skip, take) = page_window(total, start, limit);
    if take == 0 {
        return Ok(ItemsResult {
            items: Vec::new(),
            total: total_i64,
        });
    }
    let ids: Vec<i64> = seeds
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|s| s.id)
        .collect();
    let rows = load_episode_rows(db, user_id, &ids).await?;
    let mut by_id: HashMap<i64, ItemRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let items = ids.into_iter().filter_map(|id| by_id.remove(&id)).collect();
    Ok(ItemsResult {
        items,
        total: total_i64,
    })
}

/// `next_up_in_current_season` Q1 行：anchor 候选（该剧开播过的集的层级 + 时间）。
#[derive(sqlx::FromRow)]
struct AnchorEp {
    id: i64,
    season_id: Option<i64>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    recency: String,
}

/// `next_up_in_current_season` Q2 行：该剧未看完的真实集（层级，用于过滤 + 排序）。
#[derive(sqlx::FromRow)]
struct CandEp {
    id: i64,
    season_id: Option<i64>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

/// NextUp 下钻「某剧接下来」：只列用户**正在看的那个季**里、anchor（该剧 `play_count>0` 且
/// `COALESCE(last_played_date, updated_at)` 最大的集）往后、未看完且非虚拟的集，自 `start` 起按
/// 集序升序取至多 `limit` 条；同时返回同一候选集在分页前的 total。
///
/// 「没看过的季不返回」：靠 anchor 单点定位「正在看的季」，候选 `season_id` 必须等于 anchor 所在季，
/// 且不回退到第 1 季；整剧无开播记录（无 anchor）→ 直接空。
///
/// 2 条查询各 ≤3 表、应用层组装，无 N+1：Q1 `ep ⋈ season ⋈ uid`(play_count>0) 定 anchor；
/// Q2 `ep ⋈ season LEFT JOIN uid` 取该剧未看真实集 → Rust 过滤「同季 + 集序 >= anchor」→ [`load_episode_rows`]。
async fn next_up_in_current_season(
    db: &Db,
    user_id: i64,
    sid: i64,
    limit: i64,
    start: i64,
) -> Result<ItemsResult> {
    // Q1：该剧用户开播过的集 → anchor（时间最近；并列取集序较大者）。
    let played: Vec<AnchorEp> = sqlx::query_as(
        "SELECT ep.id, ep.parent_id AS season_id, ep.season_number, ep.episode_number, \
                COALESCE(uid.last_played_date, uid.updated_at) AS recency \
         FROM item ep \
         JOIN item season ON season.id = ep.parent_id \
         JOIN user_item_data uid ON uid.item_id = ep.id AND uid.user_id = ? AND uid.play_count > 0 \
         WHERE ep.type = 'episode' AND ep.is_virtual = 0 AND season.parent_id = ?",
    )
    .bind(user_id)
    .bind(sid)
    .fetch_all(db.pool())
    .await
    .context("next_up anchor")?;
    let Some(anchor) = played.iter().max_by(|a, b| {
        (a.recency.as_str(), a.season_number, a.episode_number, a.id).cmp(&(
            b.recency.as_str(),
            b.season_number,
            b.episode_number,
            b.id,
        ))
    }) else {
        return Ok(ItemsResult {
            items: Vec::new(),
            total: 0,
        }); // 整剧没开播 → 无「接下来」
    };
    let anchor_season_id = anchor.season_id;
    let anchor_key = (anchor.season_number, anchor.episode_number);

    // Q2：该剧未看完的真实集（按集序）。
    let cand: Vec<CandEp> = sqlx::query_as(
        "SELECT ep.id, ep.parent_id AS season_id, ep.season_number, ep.episode_number \
         FROM item ep \
         JOIN item season ON season.id = ep.parent_id \
         LEFT JOIN user_item_data uid ON uid.item_id = ep.id AND uid.user_id = ? \
         WHERE ep.type = 'episode' AND ep.is_virtual = 0 AND season.parent_id = ? \
           AND (uid.id IS NULL OR uid.played = FALSE) \
         ORDER BY ep.season_number, ep.episode_number, ep.id",
    )
    .bind(user_id)
    .bind(sid)
    .fetch_all(db.pool())
    .await
    .context("next_up candidates")?;

    // 只保留「anchor 同季」且集序 >= anchor 的集；total 在分页前统计。
    let all_ids: Vec<i64> = cand
        .into_iter()
        .filter(|c| {
            c.season_id == anchor_season_id && (c.season_number, c.episode_number) >= anchor_key
        })
        .map(|c| c.id)
        .collect();
    let total = all_ids.len();
    let total_i64 = i64::try_from(total).unwrap_or(i64::MAX);
    let (skip, take) = page_window(total, start, limit);
    if take == 0 {
        return Ok(ItemsResult {
            items: Vec::new(),
            total: total_i64,
        });
    }
    let ids: Vec<i64> = all_ids.into_iter().skip(skip).take(take).collect();
    let rows = load_episode_rows(db, user_id, &ids).await?;
    // load_episode_rows 用 `id IN(...)` 无序 → 按 ids（集序升序）重排，保证「接下来」顺序稳定。
    let mut by_id: HashMap<i64, ItemRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let items = ids.into_iter().filter_map(|id| by_id.remove(&id)).collect();
    Ok(ItemsResult {
        items,
        total: total_i64,
    })
}

/// 按 episode id 批量取完整 [`ItemRow`]（Q1 `item ⋈ user_item_data` 两表 + [`assemble_item_rows`]）。
/// 空输入返回空。供 NextUp 无 series 分支复用。
async fn load_episode_rows(db: &Db, user_id: i64, ids: &[i64]) -> Result<Vec<ItemRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.type = 'episode' AND i.id IN ({placeholders})"
    );
    let mut q = sqlx::query_as::<_, ItemRow>(&sql).bind(user_id);
    for id in ids {
        q = q.bind(id);
    }
    let mut rows = q.fetch_all(db.pool()).await.context("load_episode_rows")?;
    assemble_item_rows(db, &mut rows).await?;
    Ok(rows)
}

pub async fn list_seasons(db: &Db, series_id: i64) -> Result<Vec<ItemRow>> {
    let rows = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {SEASON_COLS} \
         FROM item i \
         JOIN item series_item ON series_item.id = i.parent_id \
         WHERE i.parent_id = ? AND i.type = 'season' \
         ORDER BY i.season_number"
    ))
    .bind(series_id)
    .fetch_all(db.pool())
    .await
    .context("list_seasons")?;
    Ok(rows)
}

/// 查询 Episodes（季下所有集，含剧集 / 季信息）。
///
/// **拆 4 表 JOIN 为「两表筛选 + 应用层单表批取组装」**（见 [`assemble_item_rows`]）：
/// Q1 `item ⋈ user_item_data`（`parent_id = 该季` + `type='episode'`，自身列 + 用户数据）
/// → 批取 media_source / season / series 补全 `ItemRow`，经 `EpisodeCardJson` 渲染。
pub async fn list_episodes(db: &Db, season_id: i64, user_id: i64) -> Result<Vec<ItemRow>> {
    let mut rows = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {FOLDER_COLS} \
         FROM item i \
         LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
         WHERE i.parent_id = ? AND i.type = 'episode' \
         ORDER BY i.episode_number"
    ))
    .bind(user_id)
    .bind(season_id)
    .fetch_all(db.pool())
    .await
    .context("list_episodes")?;
    assemble_item_rows(db, &mut rows).await?;
    Ok(rows)
}

/// 批量查询 folder 项（Season/Series）的子集计数，避免列表端点 N+1。
///
/// 返回 `item.id → (recursive_total, unplayed_count, season_count)`：
/// - Season：直接子集 = `parent_id` 指向该季的 episode 数；`season_count` 为 None。
/// - Series：递归子集 = 经 season 回溯到该 series 的 episode 数；
///   `season_count` = 直接子季数（供 Emby `ChildCount`）。
///
/// `unplayed_count` = 未看完集数（`user_item_data` 缺失或 `played=0`）。
/// 非文件夹项忽略；空输入返回空 map。
pub async fn child_counts_batch(
    db: &Db,
    items: &[ItemRow],
    user_id: i64,
) -> Result<HashMap<i64, (i64, i64, Option<i64>)>> {
    let mut out: HashMap<i64, (i64, i64, Option<i64>)> = HashMap::new();
    let season_ids: Vec<i64> = items
        .iter()
        .filter(|i| i.item_type == "Season")
        .map(|i| i.id)
        .collect();
    let series_ids: Vec<i64> = items
        .iter()
        .filter(|i| i.item_type == "Series")
        .map(|i| i.id)
        .collect();
    count_episodes_batch(db, &season_ids, user_id, false, &mut out).await?;
    count_episodes_batch(db, &series_ids, user_id, true, &mut out).await?;
    // Series 直接子季数 → ChildCount
    for (series_id, n) in count_seasons_batch(db, &series_ids).await? {
        if let Some(e) = out.get_mut(&series_id) {
            e.2 = Some(n);
        }
    }
    Ok(out)
}

/// 分组计数 Season 的直接子季数：`series_id → COUNT(*)`（`type='season'`）。
/// `series_ids` 为空时直接返回空 map。
async fn count_seasons_batch(db: &Db, series_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut out: HashMap<i64, i64> = HashMap::new();
    if series_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", series_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let rows = sqlx::query_as::<_, (i64, i64)>(&format!(
        "SELECT parent_id, COUNT(*) FROM item \
         WHERE type = 'season' AND parent_id IN ({placeholders}) \
         GROUP BY parent_id"
    ))
    .fetch_all(db.pool())
    .await
    .context("count_seasons_batch")?;
    for (parent_id, n) in rows {
        out.insert(parent_id, n);
    }
    Ok(out)
}

/// [`count_episodes_batch`] 的行类型（裁定 C10 命名化；COUNT 列加别名供 FromRow 映射）。
#[derive(sqlx::FromRow)]
struct EpisodeCountRow {
    parent_id: i64,
    total: i64,
    unplayed: i64,
}

/// 分组计数 episode：`series_mode=false` 按 `ep.parent_id`（季）分组；
/// `series_mode=true` 经 season 回溯按 `season.parent_id`（剧集）分组。
/// `parent_ids` 为空时直接返回。结果合并入 `out`（key=父 id, value=(total, unplayed, None)）。
async fn count_episodes_batch(
    db: &Db,
    parent_ids: &[i64],
    user_id: i64,
    series_mode: bool,
    out: &mut HashMap<i64, (i64, i64, Option<i64>)>,
) -> Result<()> {
    if parent_ids.is_empty() {
        return Ok(());
    }
    let placeholders = std::iter::repeat_n("?", parent_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = if series_mode {
        format!(
            "SELECT season.parent_id, COUNT(*) AS total, \
                    COUNT(CASE WHEN uid.id IS NULL OR uid.played = FALSE THEN 1 END) AS unplayed \
             FROM item ep \
             JOIN item season ON season.id = ep.parent_id \
             LEFT JOIN user_item_data uid ON uid.item_id = ep.id AND uid.user_id = ? \
             WHERE ep.type = 'episode' \
               AND season.parent_id IN ({placeholders}) \
             GROUP BY season.parent_id"
        )
    } else {
        format!(
            "SELECT ep.parent_id, COUNT(*) AS total, \
                    COUNT(CASE WHEN uid.id IS NULL OR uid.played = FALSE THEN 1 END) AS unplayed \
             FROM item ep \
             LEFT JOIN user_item_data uid ON uid.item_id = ep.id AND uid.user_id = ? \
             WHERE ep.type = 'episode' \
               AND ep.parent_id IN ({placeholders}) \
             GROUP BY ep.parent_id"
        )
    };
    let mut q = sqlx::query_as::<_, EpisodeCountRow>(&sql).bind(user_id);
    for id in parent_ids {
        q = q.bind(id);
    }
    let rows = q
        .fetch_all(db.pool())
        .await
        .context("count_episodes_batch")?;
    for row in rows {
        out.insert(row.parent_id, (row.total, row.unplayed, None));
    }
    Ok(())
}

/// 查询用户的收藏列表（既有调用方适配，支持按类型与分页）。
///
/// 类型为空表示不限制类型（历史语义）；`Video` 等价 `Movie`；未知类型返回空结果。
/// 行由统一 [`query_items`] 生成，与 HTTP 列表的收藏过滤共用同一套筛选与排序；
/// 分页内媒体/季/剧列的补全已由 `query_items` 完成，此处不再重复组装。
pub async fn list_favorites(
    db: &Db,
    user_id: i64,
    video_type: Option<&str>,
    limit: i64,
    start: i64,
) -> Result<ItemsResult> {
    let raw = video_type.unwrap_or("").trim();
    let item_types = if raw.is_empty() {
        Vec::new()
    } else {
        match ItemType::parse(raw) {
            Some(ty) => vec![ty],
            None => {
                return Ok(ItemsResult {
                    items: Vec::new(),
                    total: 0,
                });
            }
        }
    };
    let query = ItemQuery {
        user_id,
        item_types,
        is_favorite: true,
        limit: normalize_limit(Some(limit)),
        start: normalize_start(Some(start)),
        ..ItemQuery::default()
    };
    query_items(db, &query).await
}
/// `/Items/{id}/Similar`：相似推荐。
///
/// 优先按与目标 item 的共同 genre 数量降序（交集越多越靠前）；目标无 genre
/// 或按 genre 找不到时，回退到同库 movie/series（按社区评分降序）。两步查询：
/// 先取候选 item_id，再按 id 查 ItemRow（含 user_item_data JOIN）。
pub async fn list_similar(db: &Db, user_id: i64, item_id: i64, limit: i64) -> Result<ItemsResult> {
    // 1. 目标 item 的 genre ids + library_id（不存在/已删 → 空结果）
    let target: Option<(Vec<i64>, Option<i64>)> = {
        let row =
            sqlx::query_as::<_, (Option<i64>,)>("SELECT library_id FROM item WHERE id = ? LIMIT 1")
                .bind(item_id)
                .fetch_optional(db.pool())
                .await
                .context("similar: query target library")?;
        let Some((library_id,)) = row else {
            return Ok(ItemsResult {
                items: vec![],
                total: 0,
            });
        };
        let genre_ids: Vec<i64> =
            sqlx::query_scalar("SELECT genre_id FROM item_genre WHERE item_id = ?")
                .bind(item_id)
                .fetch_all(db.pool())
                .await
                .context("similar: query target genres")?;
        Some((genre_ids, library_id))
    };
    let (genre_ids, library_id) = target.unwrap();

    // 2a. 按共同 genre 数排序取候选
    let mut ids: Vec<i64> = Vec::new();
    if !genre_ids.is_empty() {
        let ph = std::iter::repeat_n("?", genre_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT ig.item_id FROM item_genre ig \
             JOIN item i ON i.id = ig.item_id \
             WHERE i.id != ? AND ig.genre_id IN ({ph}) \
               AND i.type IN ('movie','series') \
             GROUP BY ig.item_id \
             ORDER BY COUNT(*) DESC, i.title \
             LIMIT ?"
        );
        let mut q = sqlx::query_scalar::<_, i64>(&sql).bind(item_id);
        for gid in &genre_ids {
            q = q.bind(gid);
        }
        q = q.bind(limit);
        ids = q
            .fetch_all(db.pool())
            .await
            .context("similar: query by genre")?;
    }

    // 2b. genre 命中为空时回退同库（按社区评分降序）
    if ids.is_empty()
        && let Some(lib_id) = library_id
    {
        ids = sqlx::query_scalar(
            "SELECT id FROM item \
             WHERE id != ? AND library_id = ? \
               AND type IN ('movie','series') \
             ORDER BY COALESCE(community_rating, 0) DESC, title \
             LIMIT ?",
        )
        .bind(item_id)
        .bind(lib_id)
        .bind(limit)
        .fetch_all(db.pool())
        .await
        .context("similar: query by library")?;
    }

    if ids.is_empty() {
        return Ok(ItemsResult {
            items: vec![],
            total: 0,
        });
    }
    let id_ph = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let items = {
        let sql = format!(
            "SELECT {FOLDER_COLS} \
             FROM item i \
             LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ? \
             WHERE i.id IN ({id_ph}) ORDER BY i.title"
        );
        let mut q = sqlx::query_as::<_, ItemRow>(&sql).bind(user_id);
        for id in &ids {
            q = q.bind(id);
        }
        q.fetch_all(db.pool())
            .await
            .context("query similar items")?
    };

    Ok(ItemsResult {
        total: items.len() as i64,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_sql_only_ignores_primary_key_conflicts() {
        let cases = [
            (
                link_genre_sql(Dialect::Sqlite),
                link_genre_sql(Dialect::Mysql),
                link_genre_sql(Dialect::Postgres),
                "(item_id, genre_id)",
            ),
            (
                link_studio_sql(Dialect::Sqlite),
                link_studio_sql(Dialect::Mysql),
                link_studio_sql(Dialect::Postgres),
                "(item_id, studio_id)",
            ),
            (
                link_tag_sql(Dialect::Sqlite),
                link_tag_sql(Dialect::Mysql),
                link_tag_sql(Dialect::Postgres),
                "(item_id, tag_id)",
            ),
            (
                link_person_sql(Dialect::Sqlite),
                link_person_sql(Dialect::Mysql),
                link_person_sql(Dialect::Postgres),
                "(item_id, people_id, role)",
            ),
        ];
        for (sqlite, mysql, pg, key) in cases {
            let conflict = format!("ON CONFLICT {key} DO NOTHING");
            assert!(sqlite.contains(conflict.as_str()), "{sqlite}");
            assert!(!sqlite.contains("INSERT OR IGNORE"), "{sqlite}");
            assert!(!sqlite.contains('$'), "{sqlite}");
            assert!(
                mysql.contains("ON DUPLICATE KEY UPDATE item_id = item_id"),
                "{mysql}"
            );
            assert!(!mysql.contains("INSERT IGNORE"), "{mysql}");
            assert!(!mysql.contains('$'), "{mysql}");
            assert!(pg.contains(conflict.as_str()), "{pg}");
            assert!(pg.contains("$1"), "{pg}");
            assert!(!pg.contains('?'), "{pg}");
        }
    }
}

//! 刮削写路径 Store：TMDB ID 校验、状态迁移、虚拟集插入/实体化、刮削主字段落库
//! 与手动识别事务。
//!
//! 所有写操作都带条件守卫：领取/落状态要求条目仍是领取时的 `pending`/`scraping`
//! 且 `tmdb_id` 未变，避免旧刮削在管理员重新指定后覆盖新结果；手动识别的清旧与
//! 置 `pending` 在同一事务内提交，任一步失败全部回滚。

use anyhow::{Context, Result, bail};

use crate::db::Db;
use crate::stores::insert;

/// 数据库中 `item.tmdb_id` 的分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmdbIdKind {
    /// 未指定（NULL、空串或纯空白）。
    Missing,
    /// 规范的正整数 ID（十进制、无正负号/小数点/前导零）。
    Valid(i64),
    /// 非数字、非正数或非规范写法（旧库脏值）。
    Invalid,
}

/// 解析管理端/配置输入的正数 TMDB ID：只接受纯 ASCII 数字且数值 > 0（不忽略空白）。
/// 空串、含空白、符号、小数点、非数字或溢出一律返回 `None`。
pub fn parse_positive_tmdb_id(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok().filter(|id| *id > 0)
}

/// 归类存量 `tmdb_id`：空白视为未指定；只有规范正整数字符串才算有效，其余为旧脏值。
///
/// 旧脏值不应再进入标题搜索或反复回到 `pending`：调用方应把它落到明确失败状态。
pub fn classify_tmdb_id(raw: Option<&str>) -> TmdbIdKind {
    match raw.map(str::trim) {
        None | Some("") => TmdbIdKind::Missing,
        Some(text) => match parse_positive_tmdb_id(text) {
            Some(id) if text == id.to_string() => TmdbIdKind::Valid(id),
            _ => TmdbIdKind::Invalid,
        },
    }
}

/// 领取后的条件打标：仅当条目仍为 `pending` 且 `tmdb_id` 与领取时一致时置为 `scraping`。
///
/// 合法正整数 ID 会顺带规范化写回（去首尾空白），供后续按 ID 落库守卫比对。
/// 返回是否命中；未命中说明条目已被重新指定或领取。
///
/// # Errors
///
/// 数据库更新失败时返回错误。
pub async fn mark_scraping(
    db: &Db,
    item_id: i64,
    claimed: TmdbIdKind,
    claimed_raw: Option<&str>,
) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let result = match claimed {
        TmdbIdKind::Valid(id) => {
            sqlx::query(
                "UPDATE item SET scrape_status = 'scraping', tmdb_id = ?, updated_at = ? \
                 WHERE id = ? AND scrape_status = 'pending' \
                   AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?)",
            )
            .bind(id.to_string())
            .bind(&now)
            .bind(item_id)
            .bind(claimed_raw.unwrap_or(""))
            .execute(db.pool())
            .await
        }
        TmdbIdKind::Missing => {
            sqlx::query(
                "UPDATE item SET scrape_status = 'scraping', tmdb_id = NULL, updated_at = ? \
                 WHERE id = ? AND scrape_status = 'pending' \
                   AND TRIM(COALESCE(tmdb_id, '')) = ''",
            )
            .bind(&now)
            .bind(item_id)
            .execute(db.pool())
            .await
        }
        TmdbIdKind::Invalid => return Ok(false),
    };
    let done = result.context("标记条目 scraping 失败")?;
    Ok(done.rows_affected() == 1)
}

/// 在条目仍处于本次刮削（`scraping` 且 `tmdb_id` 仍为领取值）时写入终态。
///
/// `bump_attempt` 为 true 时同时把 `scrape_attempts` 加一（异常/跳过路径的有界重试）。
/// 返回是否命中；false 表示条目已被重新指定或状态被其它路径改写，调用方不得再写子项。
///
/// # Errors
///
/// 数据库更新失败时返回错误。
pub async fn finish_scrape(
    db: &Db,
    item_id: i64,
    claimed: TmdbIdKind,
    next: &str,
    bump_attempt: bool,
) -> Result<bool> {
    let expected = match claimed {
        TmdbIdKind::Missing => String::new(),
        TmdbIdKind::Valid(id) => id.to_string(),
        TmdbIdKind::Invalid => return Ok(false),
    };
    let now = emrs_core::emby::format_time_now();
    let done = sqlx::query(
        "UPDATE item SET scrape_status = ?, scrape_attempts = scrape_attempts + ?, updated_at = ? \
         WHERE id = ? AND scrape_status = 'scraping' \
           AND TRIM(COALESCE(tmdb_id, '')) = ?",
    )
    .bind(next)
    .bind(i64::from(bump_attempt))
    .bind(&now)
    .bind(item_id)
    .bind(expected)
    .execute(db.pool())
    .await
    .context("写入刮削状态失败")?;
    Ok(done.rows_affected() == 1)
}

/// 旧库脏 `tmdb_id`：仅当条目仍为 `pending` 且脏值未变时直接置 `failed` 并把
/// `scrape_attempts` 加一（一次即有界结束，不再请求网络）。返回是否命中。
///
/// # Errors
///
/// 数据库更新失败时返回错误。
pub async fn fail_invalid_tmdb(db: &Db, item_id: i64, raw: Option<&str>) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let done = sqlx::query(
        "UPDATE item SET scrape_status = 'failed', \
         scrape_attempts = scrape_attempts + 1, updated_at = ? \
         WHERE id = ? AND scrape_status = 'pending' \
           AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?)",
    )
    .bind(&now)
    .bind(item_id)
    .bind(raw.unwrap_or(""))
    .execute(db.pool())
    .await
    .context("记录无效 tmdb_id 失败状态出错")?;
    Ok(done.rows_affected() == 1)
}

/// 虚拟占位集的写入载荷（季/集号唯一性由 `(parent_id, episode_number)` 保证）。
pub struct VirtualEpisode<'a> {
    /// 所属媒体库 `item.library_id`（NOT NULL）。
    pub library_id: i64,
    /// 所属季 `item.id`。
    pub season_item_id: i64,
    /// 季号。
    pub season_number: i64,
    /// 集号。
    pub episode_number: i64,
    /// 集标题。
    pub title: &'a str,
    /// 播出日期（可空）。
    pub date_air: Option<&'a str>,
    /// 简介（可空）。
    pub description: Option<&'a str>,
    /// 时长（秒，可空）。
    pub runtime_secs: Option<i64>,
    /// 社区评分（可空）。
    pub community_rating: Option<f64>,
    /// 写入时间戳。
    pub now: &'a str,
}

/// 为缺失集号创建虚拟占位集并返回新 id（`is_virtual=TRUE`、`scrape_status='scraped'`）。
///
/// 同一 `(parent_id, episode_number)` 已有行（真实或虚拟）时返回 `None`，绝不覆盖
/// 真实集、也不在重扫时重复插入；查询与插入在同一事务内完成。
///
/// # Errors
///
/// 开启/提交事务、查询或 INSERT 失败时返回错误。
pub async fn insert_virtual_episode(db: &Db, ep: &VirtualEpisode<'_>) -> Result<Option<i64>> {
    let mut tx = db.pool().begin().await.context("开启虚拟集写入事务失败")?;
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM item WHERE parent_id = ? AND type = 'episode' \
         AND episode_number = ? LIMIT 1",
    )
    .bind(ep.season_item_id)
    .bind(ep.episode_number)
    .fetch_optional(&mut *tx)
    .await
    .context("查询已有剧集失败")?;
    if existing.is_some() {
        tx.rollback().await.context("回滚虚拟集事务失败")?;
        return Ok(None);
    }
    let id = insert::insert_returning_id(
        &mut *tx,
        db.dialect(),
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         season_number, episode_number, is_virtual, date_air, description, runtime, \
         community_rating, created_at, updated_at) \
         VALUES ('episode', $1, $2, 'scraped', $3, $4, $5, TRUE, $6, $7, $8, $9, $10, $11) \
         RETURNING id",
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         season_number, episode_number, is_virtual, date_air, description, runtime, \
         community_rating, created_at, updated_at) \
         VALUES ('episode', ?, ?, 'scraped', ?, ?, ?, TRUE, ?, ?, ?, ?, ?, ?)",
        |q| {
            q.bind(ep.season_item_id)
                .bind(ep.library_id)
                .bind(ep.title)
                .bind(ep.season_number)
                .bind(ep.episode_number)
                .bind(ep.date_air)
                .bind(ep.description)
                .bind(ep.runtime_secs)
                .bind(ep.community_rating)
                .bind(ep.now)
                .bind(ep.now)
        },
    )
    .await
    .context("插入虚拟单集 item 失败")?;
    tx.commit().await.context("提交虚拟集事务失败")?;
    Ok(Some(id))
}

/// 虚拟集实体化：本地文件命中 `(parent_id, episode_number)` 的虚拟行时置 `is_virtual=FALSE`
/// 并返回该 id；无虚拟行返回 `None`（由调用方按普通集处理）。
///
/// 只有 `nfo_title` 为 `Some`（存在明确本地 NFO 标题）时才覆盖标题；否则保留虚拟行
/// 已有的 TMDB 标题、简介等全部元数据。状态保持 `scraped`，不触发重新搜索。
///
/// # Errors
///
/// 事务、查询或更新失败时返回错误。
pub async fn materialize_virtual_episode(
    db: &Db,
    season_item_id: i64,
    episode_number: i64,
    nfo_title: Option<&str>,
) -> Result<Option<i64>> {
    let mut tx = db
        .pool()
        .begin()
        .await
        .context("开启虚拟集实体化事务失败")?;
    let virtual_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM item WHERE parent_id = ? AND type = 'episode' \
         AND episode_number = ? AND is_virtual = TRUE LIMIT 1",
    )
    .bind(season_item_id)
    .bind(episode_number)
    .fetch_optional(&mut *tx)
    .await
    .context("查询虚拟集失败")?;
    let Some(vid) = virtual_id else {
        tx.rollback().await.context("回滚虚拟集实体化事务失败")?;
        return Ok(None);
    };
    let now = emrs_core::emby::format_time_now();
    let result = match nfo_title {
        Some(title) => {
            sqlx::query(
                "UPDATE item SET is_virtual = FALSE, scrape_status = 'scraped', \
                 title = ?, updated_at = ? WHERE id = ?",
            )
            .bind(title)
            .bind(&now)
            .bind(vid)
            .execute(&mut *tx)
            .await
        }
        None => {
            sqlx::query(
                "UPDATE item SET is_virtual = FALSE, scrape_status = 'scraped', \
                 updated_at = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(vid)
            .execute(&mut *tx)
            .await
        }
    };
    result.context("实体化虚拟集失败")?;
    tx.commit().await.context("提交虚拟集实体化事务失败")?;
    Ok(Some(vid))
}

/// 新真实集入队所属剧集的一次必要刷新：仅当剧集当前为 `scraped`（或正在 `scraping`，
/// 此时旧在途刮削会被守卫判为过期）且有合法 TMDB ID 时，把它置回 `pending` 并清零
/// 尝试次数；不改任何子项状态与既有元数据（不重置为全量重刮）。返回是否入队。
///
/// # Errors
///
/// 查询或更新失败时返回错误。
pub async fn request_series_refresh(db: &Db, series_id: i64) -> Result<bool> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT scrape_status, tmdb_id FROM item WHERE id = ? AND type = 'series'")
            .bind(series_id)
            .fetch_optional(db.pool())
            .await
            .context("查询待刷新剧集失败")?;
    let Some((status, tmdb_id)) = row else {
        return Ok(false);
    };
    if !matches!(status.as_str(), "scraped" | "scraping")
        || !matches!(classify_tmdb_id(tmdb_id.as_deref()), TmdbIdKind::Valid(_))
    {
        return Ok(false);
    }
    let now = emrs_core::emby::format_time_now();
    let done = sqlx::query(
        "UPDATE item SET scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
         WHERE id = ? AND type = 'series' AND scrape_status IN ('scraped', 'scraping')",
    )
    .bind(&now)
    .bind(series_id)
    .execute(db.pool())
    .await
    .context("排入剧集刷新失败")?;
    Ok(done.rows_affected() == 1)
}

/// 电影刮削主字段写入载荷。
pub struct MovieScrapeUpdate<'a> {
    /// 刮削得到的 TMDB ID（十进制字符串）。
    pub tmdb_id: &'a str,
    /// TMDB 片名。
    pub title: &'a str,
    /// 简介。
    pub overview: &'a str,
    /// 上映日期。
    pub date_air: Option<&'a str>,
    /// IMDb ID。
    pub imdb_id: Option<&'a str>,
    /// 标语。
    pub tagline: Option<&'a str>,
    /// 时长（秒）。
    pub runtime_secs: Option<i64>,
    /// 制作状态。
    pub status: Option<&'a str>,
    /// 社区评分。
    pub community_rating: Option<f64>,
    /// 内容分级。
    pub official_rating: Option<&'a str>,
    /// 制作年份。
    pub production_year: Option<i64>,
    /// 排序标题。
    pub sort_title: &'a str,
}

/// 写入电影刮削主字段并置 `scraped`（带身份守卫）。
///
/// 仅当条目仍为本次领取后的 `scraping` 且 `tmdb_id` 与 `expected_tmdb`（搜索路径为空串）
/// 一致时生效；返回 false 表示期间被手动重新指定（即使指定了同一个 TMDB ID 也会重置
/// 为 `pending`）或状态已被改写，旧结果必须丢弃。
///
/// # Errors
///
/// 数据库更新失败时返回错误。
pub async fn save_movie_scrape(
    db: &Db,
    item_id: i64,
    expected_tmdb: &str,
    data: &MovieScrapeUpdate<'_>,
) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let done = sqlx::query(
        "UPDATE item SET tmdb_id = ?, title = COALESCE(?, title), \
         description = ?, date_air = ?, imdb_id = COALESCE(?, imdb_id), \
         tagline = COALESCE(?, tagline), runtime = COALESCE(?, runtime), \
         status = COALESCE(?, status), community_rating = COALESCE(?, community_rating), \
         official_rating = COALESCE(?, official_rating), \
         production_year = COALESCE(?, production_year), sort_title = COALESCE(?, sort_title), \
         scrape_status = 'scraped', updated_at = ? \
         WHERE id = ? AND scrape_status = 'scraping' \
           AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?)",
    )
    .bind(data.tmdb_id)
    .bind(data.title)
    .bind(data.overview)
    .bind(data.date_air)
    .bind(data.imdb_id)
    .bind(data.tagline)
    .bind(data.runtime_secs)
    .bind(data.status)
    .bind(data.community_rating)
    .bind(data.official_rating)
    .bind(data.production_year)
    .bind(data.sort_title)
    .bind(&now)
    .bind(item_id)
    .bind(expected_tmdb)
    .execute(db.pool())
    .await
    .context("写入电影刮削结果失败")?;
    Ok(done.rows_affected() == 1)
}

/// 剧集刮削主字段写入载荷。
pub struct TvScrapeUpdate<'a> {
    /// 刮削得到的 TMDB ID（十进制字符串）。
    pub tmdb_id: &'a str,
    /// TMDB 剧名。
    pub title: &'a str,
    /// 简介。
    pub overview: &'a str,
    /// 首播日期。
    pub date_air: Option<&'a str>,
    /// IMDb ID。
    pub imdb_id: Option<&'a str>,
    /// TVDB ID。
    pub tvdb_id: Option<&'a str>,
    /// 标语。
    pub tagline: Option<&'a str>,
    /// 制作状态。
    pub status: Option<&'a str>,
    /// 社区评分。
    pub community_rating: Option<f64>,
    /// 结束日期。
    pub end_date: Option<&'a str>,
    /// 单集时长（秒）。
    pub runtime_secs: Option<i64>,
    /// 内容分级。
    pub official_rating: Option<&'a str>,
    /// 制作年份。
    pub production_year: Option<i64>,
    /// 排序标题。
    pub sort_title: &'a str,
}

/// 写入剧集刮削主字段并置 `scraped`（带身份守卫，仅 `scraping` 且 TMDB ID 未变时生效，
/// 语义同 [`save_movie_scrape`]）。
///
/// # Errors
///
/// 数据库更新失败时返回错误。
pub async fn save_tv_scrape(
    db: &Db,
    item_id: i64,
    expected_tmdb: &str,
    data: &TvScrapeUpdate<'_>,
) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let done = sqlx::query(
        "UPDATE item SET tmdb_id = ?, title = COALESCE(?, title), \
         description = ?, date_air = ?, imdb_id = COALESCE(?, imdb_id), tvdb_id = COALESCE(?, tvdb_id), \
         tagline = COALESCE(?, tagline), status = COALESCE(?, status), \
         community_rating = COALESCE(?, community_rating), end_date = COALESCE(?, end_date), \
         runtime = COALESCE(?, runtime), official_rating = COALESCE(?, official_rating), \
         production_year = COALESCE(?, production_year), sort_title = COALESCE(?, sort_title), \
         scrape_status = 'scraped', updated_at = ? \
         WHERE id = ? AND scrape_status = 'scraping' \
           AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?)",
    )
    .bind(data.tmdb_id)
    .bind(data.title)
    .bind(data.overview)
    .bind(data.date_air)
    .bind(data.imdb_id)
    .bind(data.tvdb_id)
    .bind(data.tagline)
    .bind(data.status)
    .bind(data.community_rating)
    .bind(data.end_date)
    .bind(data.runtime_secs)
    .bind(data.official_rating)
    .bind(data.production_year)
    .bind(data.sort_title)
    .bind(&now)
    .bind(item_id)
    .bind(expected_tmdb)
    .execute(db.pool())
    .await
    .context("写入剧集刮削结果失败")?;
    Ok(done.rows_affected() == 1)
}

/// 读取本条刮削结果的写租约令牌：仅当条目仍为 `scraped` 且 `tmdb_id` 为本次结果时
/// 返回 `updated_at`。之后的手动识别/新刮削会更新状态、`tmdb_id` 或 `updated_at`，
/// 使旧令牌失效，用于约束主字段落库之后仍跨上游长请求的关联/图片/子项写入。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn scrape_result_token(db: &Db, item_id: i64, tmdb_id: &str) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT updated_at FROM item WHERE id = ? AND scrape_status = 'scraped' \
         AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?)",
    )
    .bind(item_id)
    .bind(tmdb_id)
    .fetch_optional(db.pool())
    .await
    .context("读取刮削写租约失败")
}

/// 复核写租约：条目仍为 `scraped`、`tmdb_id` 与 `updated_at` 均与落库时一致才返回 true。
/// 手动识别（无论是否同一个 TMDB ID）置 `pending` 并刷新 `updated_at`，旧租约立即失效。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn scrape_token_current(
    db: &Db,
    item_id: i64,
    tmdb_id: &str,
    token: &str,
) -> Result<bool> {
    let hit: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM item WHERE id = ? AND scrape_status = 'scraped' \
         AND TRIM(COALESCE(tmdb_id, '')) = TRIM(?) AND updated_at = ?",
    )
    .bind(item_id)
    .bind(tmdb_id)
    .bind(token)
    .fetch_optional(db.pool())
    .await
    .context("复核刮削写租约失败")?;
    Ok(hit.is_some())
}

/// 手动识别指定 TMDB ID：清旧元数据与置 `pending` 在同一事务内提交。
///
/// `tmdb_id` 必须为正数；`clear_metadata` 为 true 时删除分类/演员/制片/标签关联与
/// 图片，并清空旧文本字段（imdb/tvdb 总是清空，尝试次数归零）。条目不存在或类型
/// 不是 movie/series 时返回 `Ok(false)` 且不改任何数据。
///
/// 任一步数据库错误都会通过 `?` 返回并回滚整笔事务；只有提交成功后调用方才应
/// 认为状态已变为 `pending` 并唤醒刮削阶段。
///
/// # Errors
///
/// `tmdb_id <= 0`、开启/提交事务或任一语句失败时返回错误；出错时全部修改撤销。
pub async fn manual_identify(
    db: &Db,
    item_id: i64,
    tmdb_id: i64,
    clear_metadata: bool,
) -> Result<bool> {
    if tmdb_id <= 0 {
        bail!("tmdb_id 必须为正数: {tmdb_id}");
    }
    let now = emrs_core::emby::format_time_now();
    let mut tx = db.pool().begin().await.context("开启手动识别事务失败")?;
    let updated = sqlx::query(
        "UPDATE item SET tmdb_id = ?, imdb_id = NULL, tvdb_id = NULL, \
         scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
         WHERE id = ? AND type IN ('movie', 'series')",
    )
    .bind(tmdb_id.to_string())
    .bind(&now)
    .bind(item_id)
    .execute(&mut *tx)
    .await
    .context("手动识别：更新条目失败")?;
    if updated.rows_affected() == 0 {
        tx.rollback().await.context("回滚手动识别事务失败")?;
        return Ok(false);
    }
    if clear_metadata {
        for sql in [
            "DELETE FROM item_genre WHERE item_id = ?",
            "DELETE FROM item_people WHERE item_id = ?",
            "DELETE FROM item_studio WHERE item_id = ?",
            "DELETE FROM item_tag WHERE item_id = ?",
            "DELETE FROM item_image WHERE parent_type = 'item' AND parent_id = ?",
        ] {
            sqlx::query(sql)
                .bind(item_id)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("手动识别：清理旧元数据失败: {sql}"))?;
        }
        sqlx::query(
            "UPDATE item SET description = NULL, tagline = NULL, end_date = NULL, \
             runtime = NULL, community_rating = NULL, official_rating = NULL, \
             updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(item_id)
        .execute(&mut *tx)
        .await
        .context("手动识别：清空旧文本元数据失败")?;
    }
    tx.commit().await.context("提交手动识别事务失败")?;
    Ok(true)
}

/// 刮削状态分布行：指定状态及该状态下的条目数。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScrapeStatusCount {
    /// 条目刮削状态（pending/scraping/scraped/none/failed）。
    pub scrape_status: String,
    /// 该状态范围内的 movie/series 条目数。
    pub count: i64,
}

/// 按状态统计范围内 movie/series 的刮削分布。
///
/// `library_id` 为 `Some` 时限定该库；`only_missing_tmdb` 为 true 时仅统计尚无
/// TMDB ID 的条目。数据库查询失败时返回错误，由调用方明确失败，不用空分布冒充
/// “没有候选”。
pub async fn scrape_status_counts(
    db: &Db,
    library_id: Option<i64>,
    only_missing_tmdb: bool,
) -> Result<Vec<ScrapeStatusCount>> {
    let mut sql = String::from(
        "SELECT scrape_status, COUNT(*) AS count FROM item \
         WHERE type IN ('movie', 'series')",
    );
    if only_missing_tmdb {
        sql.push_str(" AND (tmdb_id IS NULL OR tmdb_id = '')");
    }
    if library_id.is_some() {
        sql.push_str(" AND library_id = ?");
    }
    sql.push_str(" GROUP BY scrape_status");
    let mut q = sqlx::query_as::<_, ScrapeStatusCount>(&sql);
    if let Some(lid) = library_id {
        q = q.bind(lid);
    }
    q.fetch_all(db.pool()).await.context("查询刮削状态分布失败")
}

/// 强制刮削：把范围内 movie/series 重置为 `pending` 并清零尝试次数。
///
/// 返回受影响条目数；`library_id` 为 `Some` 时限定该库。无论是否配置 TMDB key
/// 都可执行此重置，数据库更新失败时返回错误。
pub async fn reset_scrape_pending(db: &Db, library_id: Option<i64>) -> Result<u64> {
    let now = emrs_core::emby::format_time_now();
    let sql = if library_id.is_some() {
        "UPDATE item SET scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
         WHERE type IN ('movie', 'series') AND library_id = ?"
    } else {
        "UPDATE item SET scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
         WHERE type IN ('movie', 'series')"
    };
    let mut q = sqlx::query(sql).bind(&now);
    if let Some(lid) = library_id {
        q = q.bind(lid);
    }
    let result = q
        .execute(db.pool())
        .await
        .context("强制刮削重置条目状态失败")?;
    Ok(result.rows_affected())
}

/// 管理端按刮削状态列出的条目行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScrapeStatusItemRow {
    /// 条目 id。
    pub id: i64,
    /// 条目标题。
    pub title: String,
    /// 条目类型（movie/series/season/episode）。
    pub item_type: String,
    /// 当前刮削状态。
    pub scrape_status: Option<String>,
    /// 已写入的 TMDB ID。
    pub tmdb_id: Option<String>,
}

/// 按刮削状态列出管理端候选条目（按 id 升序，最多 200 条）。
///
/// 数据库查询失败时返回错误。
pub async fn list_items_by_status(db: &Db, status: &str) -> Result<Vec<ScrapeStatusItemRow>> {
    sqlx::query_as::<_, ScrapeStatusItemRow>(
        "SELECT id, title, type AS item_type, scrape_status, tmdb_id FROM item \
         WHERE scrape_status = ? ORDER BY id LIMIT 200",
    )
    .bind(status)
    .fetch_all(db.pool())
    .await
    .context("按刮削状态查询条目失败")
}

#[cfg(test)]
mod tests {
    use super::{TmdbIdKind, classify_tmdb_id, parse_positive_tmdb_id};

    /// 管理端输入只接受纯 ASCII 数字的正数；空白/符号/小数/溢出均拒绝。
    #[test]
    fn positive_tmdb_id_accepts_only_plain_positive_digits() {
        assert_eq!(parse_positive_tmdb_id("550"), Some(550));
        for bad in [
            "",
            "0",
            "-1",
            "+1",
            " 550 ",
            "550 ",
            "1.5",
            "12a",
            "abc",
            "9223372036854775808",
        ] {
            assert_eq!(parse_positive_tmdb_id(bad), None, "应拒绝 {bad:?}");
        }
    }

    /// 存量值分类：空白缺失；规范正整数有效；非规范/脏值进入 Invalid（不再请求或循环）。
    #[test]
    fn stored_tmdb_id_classification_distinguishes_dirty_values() {
        assert_eq!(classify_tmdb_id(None), TmdbIdKind::Missing);
        assert_eq!(classify_tmdb_id(Some("")), TmdbIdKind::Missing);
        assert_eq!(classify_tmdb_id(Some("   ")), TmdbIdKind::Missing);
        assert_eq!(classify_tmdb_id(Some("550")), TmdbIdKind::Valid(550));
        assert_eq!(classify_tmdb_id(Some(" 550 ")), TmdbIdKind::Valid(550));
        for dirty in [
            "0",
            "-5",
            "12.5",
            "12a",
            "abc",
            "00123",
            "9223372036854775808",
        ] {
            assert_eq!(
                classify_tmdb_id(Some(dirty)),
                TmdbIdKind::Invalid,
                "应判为脏值: {dirty:?}"
            );
        }
    }
}

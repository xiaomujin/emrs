//! 扫描导入写入：来源身份匹配、原地刷新、条目与 NFO 元数据写入及新电影首源事务。
//!
//! 来源是实际扫描到的本地视频或 `.strm` 文件（规范路径 + mtime 纳秒 + 大小）；播放目标是
//! 本地视频路径或 `.strm` 解析出的 URL（`protocol` / `path` / `remote_path`）。匹配优先同库
//! `origin_path`；仅旧库 `origin_path IS NULL` 的行才按旧播放目标回退并回填来源。来源文件
//! 不变时不写源；被替换或目标变化时用单条 UPDATE 原地刷新并复位旧探测信息，保留 uuid、
//! 条目归属与用户数据。新源总是追加，绝不按 `item_id` 删除其它来源。新建电影的首个媒体源
//! 与电影条目写入同一事务，任一 SQL 失败整体回滚，不留下无来源电影。

use anyhow::{Context, Result};

use super::insert;
use crate::db::{Db, Dialect};
use crate::filename::{self, ParsedName};

/// 扫描匹配需要的 `media_source` 身份与指纹快照。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScanSourceRow {
    pub id: i64,
    pub item_id: i64,
    pub uuid: String,
    pub status: String,
    pub protocol: String,
    pub path: Option<String>,
    pub remote_path: Option<String>,
    pub origin_path: Option<String>,
    pub origin_mtime_ns: Option<i64>,
    pub origin_size: Option<i64>,
}

/// 实际扫描到的来源文件（本地视频或 `.strm`）身份：规范路径 + 指纹。
#[derive(Debug, Clone)]
pub struct SourceOrigin {
    pub path: String,
    pub mtime_ns: Option<i64>,
    pub size: Option<i64>,
}

/// 播放目标（`protocol` 与互斥的 `path` / `remote_path`）。
#[derive(Debug, Clone)]
pub struct PlaybackTarget {
    pub protocol: String,
    pub path: Option<String>,
    pub remote_path: Option<String>,
}

impl PlaybackTarget {
    /// 由解析后的播放路径构造：`local` 写 `path`，其余（strm/url）写 `remote_path`。
    pub fn from_parsed(path_type: &str, path_url: &str) -> Self {
        let protocol = match path_type {
            "local" => "file",
            "url" => "url",
            "strm" => "strm",
            other => other,
        }
        .to_string();
        let local = path_type == "local";
        Self {
            protocol,
            path: local.then(|| path_url.to_string()),
            remote_path: (!local).then(|| path_url.to_string()),
        }
    }

    /// 新源/刷新后的初始状态：本地文件待探测，其余直接可用。
    fn initial_status(&self) -> &'static str {
        if self.protocol == "file" {
            "pending"
        } else {
            "ok"
        }
    }
}

/// 扫描一个文件得到的来源写入内容。
#[derive(Debug, Clone)]
pub struct ScannedSource {
    pub item_id: i64,
    pub name: String,
    pub target: PlaybackTarget,
    pub origin: SourceOrigin,
    pub container: Option<String>,
    pub file_size: Option<i64>,
}

/// 尚未绑定条目的扫描源写入内容，供新电影与首源共用同一事务。
#[derive(Debug, Clone)]
pub struct SourceDraft {
    pub name: String,
    pub target: PlaybackTarget,
    pub origin: SourceOrigin,
    pub container: Option<String>,
    pub file_size: Option<i64>,
}

impl SourceDraft {
    /// 绑定已确定的条目 id，形成一条待写入的媒体源。
    pub fn bind(&self, item_id: i64) -> ScannedSource {
        ScannedSource {
            item_id,
            name: self.name.clone(),
            target: self.target.clone(),
            origin: self.origin.clone(),
            container: self.container.clone(),
            file_size: self.file_size,
        }
    }
}

/// 一条媒体源的保存结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedSource {
    /// 保存或复用的 `media_source.id`。
    pub media_source_id: i64,
    /// 是否复用未变的旧源（含旧库来源回填）。
    pub reused: bool,
}

/// 新电影与首个媒体源在同一事务内写入的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewMovieImport {
    /// 本次插入的 `item.id`。
    pub item_id: i64,
    /// 本次插入的首个 `media_source.id`。
    pub media_source_id: i64,
}

/// 电影识别键：优先 NFO，其次文件名 provider/年份（由调用方合并后传入）。
#[derive(Debug, Clone, Default)]
pub struct MovieIdentity {
    pub title: String,
    pub year: Option<i32>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<String>,
}

/// NFO 标量元数据更新内容；标题仅参与 `sort_title` 推导，不覆盖条目标题。
#[derive(Debug, Clone, Copy)]
pub struct ItemMetadata<'a> {
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub date_air: Option<&'a str>,
    pub year: Option<i32>,
    pub tmdb_id: Option<&'a str>,
    pub imdb_id: Option<&'a str>,
    pub tvdb_id: Option<&'a str>,
    pub runtime: Option<i64>,
    pub tagline: Option<&'a str>,
    pub status: Option<&'a str>,
    pub official_rating: Option<&'a str>,
    pub community_rating: Option<f64>,
}

/// 同库按 `origin_path` 查已有媒体源（最高优先级）。
pub async fn find_by_origin(
    db: &Db,
    library_id: i64,
    origin_path: &str,
) -> Result<Option<ScanSourceRow>> {
    sqlx::query_as::<_, ScanSourceRow>(
        "SELECT ms.id, ms.item_id, ms.uuid, ms.status, ms.protocol, ms.path, ms.remote_path, \
                ms.origin_path, ms.origin_mtime_ns, ms.origin_size \
         FROM media_source ms JOIN item i ON i.id = ms.item_id \
         WHERE i.library_id = ? AND ms.origin_path = ? ORDER BY ms.id LIMIT 1",
    )
    .bind(library_id)
    .bind(origin_path)
    .fetch_optional(db.pool())
    .await
    .context("按 origin_path 查询媒体源失败")
}

/// 旧库兼容：仅 `origin_path IS NULL` 的行按旧播放目标回退匹配。
///
/// 已有非空 `origin_path` 的其它来源即使目标相同也绝不匹配，避免覆盖另一来源。
pub async fn find_legacy_by_target(
    db: &Db,
    library_id: i64,
    target: &str,
) -> Result<Option<ScanSourceRow>> {
    sqlx::query_as::<_, ScanSourceRow>(
        "SELECT ms.id, ms.item_id, ms.uuid, ms.status, ms.protocol, ms.path, ms.remote_path, \
                ms.origin_path, ms.origin_mtime_ns, ms.origin_size \
         FROM media_source ms JOIN item i ON i.id = ms.item_id \
         WHERE i.library_id = ? AND ms.origin_path IS NULL \
           AND (ms.path = ? OR ms.remote_path = ?) ORDER BY ms.id LIMIT 1",
    )
    .bind(library_id)
    .bind(target)
    .bind(target)
    .fetch_optional(db.pool())
    .await
    .context("按旧播放目标查询媒体源失败")
}

/// 扫描来源匹配：优先同库 `origin_path`，未命中时仅旧库空来源行按播放目标回退。
pub async fn find_existing_source(
    db: &Db,
    library_id: i64,
    origin: &SourceOrigin,
    target: &PlaybackTarget,
) -> Result<Option<ScanSourceRow>> {
    if let Some(row) = find_by_origin(db, library_id, &origin.path).await? {
        return Ok(Some(row));
    }
    let legacy_target = target
        .path
        .as_deref()
        .or(target.remote_path.as_deref())
        .unwrap_or("");
    find_legacy_by_target(db, library_id, legacy_target).await
}

/// 旧行只回填来源路径/指纹，不改 uuid、所属条目与已探测元数据。
pub async fn backfill_origin(
    db: &Db,
    source_id: i64,
    origin: &SourceOrigin,
    now: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE media_source SET origin_path = ?, origin_mtime_ns = ?, origin_size = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(&origin.path)
    .bind(origin.mtime_ns)
    .bind(origin.size)
    .bind(now)
    .bind(source_id)
    .execute(db.pool())
    .await
    .context("回填媒体源来源指纹失败")?;
    Ok(())
}

/// 追加一条新源并用单语句取回本次自增 id（不删除同条目既有源）。
pub async fn insert_source(db: &Db, scanned: &ScannedSource, uuid: &str, now: &str) -> Result<i64> {
    insert_source_row(db.pool(), db.dialect(), scanned, uuid, now).await
}

/// 在给定执行器上插入媒体源并确定性取回本次自增 id。
async fn insert_source_row<'e, E>(
    executor: E,
    dialect: Dialect,
    scanned: &'e ScannedSource,
    uuid: &'e str,
    now: &'e str,
) -> Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let status = scanned.target.initial_status();
    insert::insert_returning_id(
        executor,
        dialect,
        "INSERT INTO media_source (uuid, item_id, name, status, protocol, path, remote_path, \
         container, file_size, file_duration, metadata, chapters, origin_path, origin_mtime_ns, \
         origin_size, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, '[]', '[]', \
                 $10, $11, $12, $13, $14) RETURNING id",
        "INSERT INTO media_source (uuid, item_id, name, status, protocol, path, remote_path, \
         container, file_size, file_duration, metadata, chapters, origin_path, origin_mtime_ns, \
         origin_size, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, '[]', '[]', ?, ?, ?, ?, ?)",
        |q| {
            q.bind(uuid)
                .bind(scanned.item_id)
                .bind(&scanned.name)
                .bind(status)
                .bind(&scanned.target.protocol)
                .bind(&scanned.target.path)
                .bind(&scanned.target.remote_path)
                .bind(&scanned.container)
                .bind(scanned.file_size)
                .bind(&scanned.origin.path)
                .bind(scanned.origin.mtime_ns)
                .bind(scanned.origin.size)
                .bind(now)
                .bind(now)
        },
    )
    .await
    .context("插入 media_source 失败")
}

/// 来源文件指纹变化或播放目标变化：原地刷新原行并复位旧探测信息。
///
/// 保留 id / uuid / item_id / created_at；更新 protocol、path/remote_path、容器、大小、
/// 来源指纹；status 按新目标复位（本地文件 `pending`、直链 `ok`），清空旧时长、metadata
/// 与 chapters，等待对应渠道重新回填。
pub async fn refresh_source(
    db: &Db,
    source_id: i64,
    scanned: &ScannedSource,
    now: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE media_source SET name = ?, status = ?, protocol = ?, path = ?, remote_path = ?, \
         container = ?, file_size = ?, file_duration = NULL, metadata = NULL, chapters = NULL, \
         origin_path = ?, origin_mtime_ns = ?, origin_size = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&scanned.name)
    .bind(scanned.target.initial_status())
    .bind(&scanned.target.protocol)
    .bind(&scanned.target.path)
    .bind(&scanned.target.remote_path)
    .bind(&scanned.container)
    .bind(scanned.file_size)
    .bind(&scanned.origin.path)
    .bind(scanned.origin.mtime_ns)
    .bind(scanned.origin.size)
    .bind(now)
    .bind(source_id)
    .execute(db.pool())
    .await
    .context("刷新 media_source 来源/目标失败")?;
    Ok(())
}

/// 落一条媒体源并返回保存结果。
///
/// - 旧库空来源回填：只补 origin_path/指纹，保留 uuid 与旧探测元数据。
/// - 同一来源且指纹、播放目标、协议均未变：不写库（重扫不重置探测状态）。
/// - 同一来源被替换或目标改变：原地刷新并复位旧探测信息，uuid 与条目归属不变。
/// - 其它：追加新源（新 uuid），绝不删除同条目既有来源。
pub async fn save_source(
    db: &Db,
    item_id: i64,
    source: &SourceDraft,
    now: &str,
    matched: Option<ScanSourceRow>,
) -> Result<SavedSource> {
    let scanned = source.bind(item_id);
    if let Some(src) = matched {
        if src.origin_path.is_none() {
            backfill_origin(db, src.id, &source.origin, now).await?;
            return Ok(SavedSource {
                media_source_id: src.id,
                reused: true,
            });
        }
        let same_origin =
            src.origin_mtime_ns == source.origin.mtime_ns && src.origin_size == source.origin.size;
        let same_target = src.protocol == scanned.target.protocol
            && src.path.as_deref() == scanned.target.path.as_deref()
            && src.remote_path.as_deref() == scanned.target.remote_path.as_deref();
        if same_origin && same_target {
            return Ok(SavedSource {
                media_source_id: src.id,
                reused: true,
            });
        }
        refresh_source(db, src.id, &scanned, now).await?;
        return Ok(SavedSource {
            media_source_id: src.id,
            reused: false,
        });
    }
    let uuid = uuid::Uuid::new_v4().to_string();
    let media_source_id = insert_source(db, &scanned, &uuid, now).await?;
    Ok(SavedSource {
        media_source_id,
        reused: false,
    })
}

/// 同库按有效 provider id 匹配电影：tmdb → imdb → tvdb（空串忽略）。
pub async fn find_movie_by_provider(
    db: &Db,
    library_id: i64,
    identity: &MovieIdentity,
) -> Result<Option<i64>> {
    for (column, value) in [
        ("tmdb_id", identity.tmdb_id.as_deref()),
        ("imdb_id", identity.imdb_id.as_deref()),
        ("tvdb_id", identity.tvdb_id.as_deref()),
    ] {
        let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        let sql = format!(
            "SELECT id FROM item WHERE library_id = ? AND type = 'movie' AND {column} = ? \
             ORDER BY id LIMIT 1"
        );
        let id = sqlx::query_scalar::<_, i64>(&sql)
            .bind(library_id)
            .bind(value)
            .fetch_optional(db.pool())
            .await
            .with_context(|| format!("按 {column} 查询电影失败"))?;
        if let Some(id) = id {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// 同目录按稳定的片名+年份版本复用电影：对比条目片名/年份或已有来源文件名的解析结果。
///
/// SQL 仅在同一目录前缀内按标题/文件名缩小候选并带回真实来源路径；Rust 端严格比较
/// `parent == origin_dir`（`dir/%` 会包含子目录，不算同目录）。显式冲突的 provider id
/// 或已知年份不得被标题弱匹配绕过，冲突候选直接跳过。按条目 id 稳定取首个。
pub async fn find_movie_by_dir_title_year(
    db: &Db,
    library_id: i64,
    origin_dir: &str,
    parsed: &ParsedName,
    identity: &MovieIdentity,
) -> Result<Option<i64>> {
    #[derive(sqlx::FromRow)]
    struct DirMovieRow {
        id: i64,
        title: String,
        production_year: Option<i64>,
        tmdb_id: Option<String>,
        imdb_id: Option<String>,
        tvdb_id: Option<String>,
        source_name: String,
        source_path: Option<String>,
    }

    let prefix = format!("{}/%", escape_like(origin_dir));
    let title_like = format!("%{}%", escape_like(&parsed.title.to_ascii_lowercase()));
    let rows = sqlx::query_as::<_, DirMovieRow>(
        "SELECT i.id AS id, i.title AS title, i.production_year AS production_year, \
                i.tmdb_id AS tmdb_id, i.imdb_id AS imdb_id, i.tvdb_id AS tvdb_id, \
                ms.name AS source_name, COALESCE(ms.origin_path, ms.path) AS source_path \
         FROM item i JOIN media_source ms ON ms.item_id = i.id \
         WHERE i.library_id = ? AND i.type = 'movie' \
           AND (ms.origin_path LIKE ? ESCAPE '!' \
                OR (ms.origin_path IS NULL AND ms.path LIKE ? ESCAPE '!')) \
           AND (LOWER(i.title) = LOWER(?) \
                OR (? <> '' AND LOWER(ms.name) LIKE ? ESCAPE '!')) \
         ORDER BY i.id, ms.id",
    )
    .bind(library_id)
    .bind(&prefix)
    .bind(&prefix)
    .bind(&identity.title)
    .bind(&parsed.title)
    .bind(&title_like)
    .fetch_all(db.pool())
    .await
    .context("按目录查询电影版本失败")?;

    let identity_year = identity.year.map(i64::from);
    let parsed_year = parsed.year.map(i64::from);
    for row in rows {
        // LIKE 只是候选前缀；严格比较真实来源文件的父目录，排除子目录同名影片。
        let same_dir = row
            .source_path
            .as_deref()
            .and_then(|path| path.rsplit_once('/'))
            .is_some_and(|(parent, _)| parent == origin_dir);
        if !same_dir {
            continue;
        }
        let from_file = filename::parse_filename(&row.source_name);
        let file_year = from_file.year.map(i64::from);
        // 强身份/年份冲突：任一侧显式给出不同值即不可复用，未知不算冲突。
        let provider_conflict = [
            (identity.tmdb_id.as_deref(), row.tmdb_id.as_deref()),
            (identity.tmdb_id.as_deref(), from_file.tmdb_id.as_deref()),
            (identity.imdb_id.as_deref(), row.imdb_id.as_deref()),
            (identity.imdb_id.as_deref(), from_file.imdb_id.as_deref()),
            (identity.tvdb_id.as_deref(), row.tvdb_id.as_deref()),
            (identity.tvdb_id.as_deref(), from_file.tvdb_id.as_deref()),
        ]
        .into_iter()
        .any(|(current, candidate)| conflicting_ids(current, candidate));
        let year_conflict = [identity_year, parsed_year]
            .into_iter()
            .flatten()
            .any(|current| {
                [row.production_year, file_year]
                    .into_iter()
                    .flatten()
                    .any(|candidate| current != candidate)
            });
        if provider_conflict || year_conflict {
            continue;
        }
        let by_item =
            row.title.eq_ignore_ascii_case(&identity.title) && row.production_year == identity_year;
        let by_file =
            from_file.title.eq_ignore_ascii_case(&parsed.title) && from_file.year == parsed.year;
        if by_item || by_file {
            return Ok(Some(row.id));
        }
    }
    Ok(None)
}

/// 两端都显式给出同类 provider id 且不同即冲突；空串视为未给出。
fn conflicting_ids(current: Option<&str>, candidate: Option<&str>) -> bool {
    match (
        current.map(str::trim).filter(|v| !v.is_empty()),
        candidate.map(str::trim).filter(|v| !v.is_empty()),
    ) {
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// 在给定执行器上插入电影条目并确定性取回本次自增 id。
async fn insert_movie_row<'e, E>(
    executor: E,
    dialect: Dialect,
    library_id: i64,
    identity: &'e MovieIdentity,
    now: &'e str,
) -> Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let year = identity.year.map(i64::from);
    insert::insert_returning_id(
        executor,
        dialect,
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, production_year, \
         tmdb_id, imdb_id, tvdb_id, created_at, updated_at) \
         VALUES ('movie', NULL, $1, 'pending', $2, $3, $4, $5, $6, $7, $8) RETURNING id",
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, production_year, \
         tmdb_id, imdb_id, tvdb_id, created_at, updated_at) \
         VALUES ('movie', NULL, ?, 'pending', ?, ?, ?, ?, ?, ?, ?)",
        |q| {
            q.bind(library_id)
                .bind(&identity.title)
                .bind(year)
                .bind(identity.tmdb_id.as_deref())
                .bind(identity.imdb_id.as_deref())
                .bind(identity.tvdb_id.as_deref())
                .bind(now)
                .bind(now)
        },
    )
    .await
    .context("插入 movie item 失败")
}

/// 新建电影与首个媒体源：调用前须完成扫描文件 IO，两条 INSERT 在同一事务内提交。
///
/// 传入的 `source` 尚未绑定条目；事务先取得本次电影 id，再以该 id 插入首源并生成新
/// uuid。任一 INSERT 或提交失败都返回错误并整体回滚，不留下没有媒体源的电影。
pub async fn insert_movie_with_source(
    db: &Db,
    library_id: i64,
    identity: &MovieIdentity,
    source: &SourceDraft,
    now: &str,
) -> Result<NewMovieImport> {
    let uuid = uuid::Uuid::new_v4().to_string();
    let mut tx = db
        .pool()
        .begin()
        .await
        .context("开启新电影与首源事务失败")?;
    let item_id = insert_movie_row(&mut *tx, db.dialect(), library_id, identity, now).await?;
    let media_source_id =
        insert_source_row(&mut *tx, db.dialect(), &source.bind(item_id), &uuid, now).await?;
    tx.commit().await.context("提交新电影与首源事务失败")?;
    Ok(NewMovieImport {
        item_id,
        media_source_id,
    })
}

/// 仅补写电影缺失的 provider id / 年份（COALESCE，不覆盖已有 NFO/刮削值）。
pub async fn fill_movie_identity(db: &Db, item_id: i64, identity: &MovieIdentity) -> Result<()> {
    if identity.tmdb_id.is_none()
        && identity.imdb_id.is_none()
        && identity.tvdb_id.is_none()
        && identity.year.is_none()
    {
        return Ok(());
    }
    sqlx::query(
        "UPDATE item SET tmdb_id = COALESCE(tmdb_id, ?), imdb_id = COALESCE(imdb_id, ?), \
         tvdb_id = COALESCE(tvdb_id, ?), production_year = COALESCE(production_year, ?) \
         WHERE id = ? AND type = 'movie'",
    )
    .bind(identity.tmdb_id.as_deref())
    .bind(identity.imdb_id.as_deref())
    .bind(identity.tvdb_id.as_deref())
    .bind(identity.year.map(i64::from))
    .bind(item_id)
    .execute(db.pool())
    .await
    .context("补写电影 provider/年份失败")?;
    Ok(())
}

/// 创建或获取 season/episode 子条目记录（parent_id 自引用树）。
///
/// 唯一键：
/// - season: (parent_id, season_number)
/// - episode: (parent_id, episode_number)
///
/// 返回 `(id, 是否本次新建)`。已有集仅在 `refresh_title`（存在明确本地 NFO 标题）
/// 时才更新标题，避免无 NFO 重扫覆盖已刮削标题；其它类型标题保持不动。
#[allow(clippy::too_many_arguments)]
pub async fn upsert_item(
    db: &Db,
    library_id: i64,
    item_type: &str,
    parent_id: Option<i64>,
    title: &str,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    refresh_title: bool,
) -> Result<(i64, bool)> {
    let now = emrs_core::emby::format_time_now();

    // 查询已有行（按 type 区分唯一键）
    let existing: Option<i64> = match item_type {
        "season" => {
            sqlx::query_scalar(
                "SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
                 AND season_number = ? LIMIT 1",
            )
            .bind(parent_id.unwrap_or(0))
            .bind(season_number.unwrap_or(0))
            .fetch_optional(db.pool())
            .await?
        }
        "episode" => {
            sqlx::query_scalar(
                "SELECT id FROM item WHERE parent_id = ? AND type = 'episode' \
                 AND episode_number = ? LIMIT 1",
            )
            .bind(parent_id.unwrap_or(0))
            .bind(episode_number.unwrap_or(0))
            .fetch_optional(db.pool())
            .await?
        }
        _ => None,
    };

    if let Some(id) = existing {
        // 仅明确本地 NFO 提供标题时才更新已有集标题。
        if item_type == "episode" && refresh_title {
            sqlx::query("UPDATE item SET title = ?, updated_at = ? WHERE id = ?")
                .bind(title)
                .bind(&now)
                .bind(id)
                .execute(db.pool())
                .await?;
        }
        Ok((id, false))
    } else {
        let id = insert::insert_returning_id(
            db.pool(),
            db.dialect(),
            "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
             season_number, episode_number, created_at, updated_at) \
             VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8) RETURNING id",
            "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
             season_number, episode_number, created_at, updated_at) \
             VALUES (?, ?, ?, 'pending', ?, ?, ?, ?, ?)",
            |q| {
                q.bind(item_type)
                    .bind(parent_id)
                    .bind(library_id)
                    .bind(title)
                    .bind(season_number)
                    .bind(episode_number)
                    .bind(&now)
                    .bind(&now)
            },
        )
        .await
        .context("插入 item 失败")?;
        Ok((id, true))
    }
}

/// 创建或获取 series 条目,以剧集磁盘目录 `source_dir` 为稳定身份锚。
///
/// series.title 会被 Scrape 改写为 TMDB 标题,不能作跨扫描去重键;而剧集在磁盘上的
/// 目录对同一剧稳定、且新增一集文件仍落在同目录下。匹配顺序:
/// 1. 按 (library_id, type='series', source_dir) 命中 → 复用;
/// 2. 未命中再按 title 命中(兼容 source_dir 引入前的历史 NULL 行)→ 回填 source_dir 后复用;
/// 3. 都未命中 → 新建并写入 source_dir。
///
/// 注:并发重复由外层 SCAN_MUTEX 串行化 + SELECT-then-INSERT 保证(schema 无唯一约束兜底)。
pub async fn upsert_series_item(
    db: &Db,
    library_id: i64,
    series_name: &str,
    series_dir: &str,
) -> Result<i64> {
    let now = emrs_core::emby::format_time_now();

    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM item WHERE library_id = ? AND type = 'series' AND source_dir = ? LIMIT 1",
    )
    .bind(library_id)
    .bind(series_dir)
    .fetch_optional(db.pool())
    .await?
    {
        return Ok(id);
    }

    // 兼容历史行:source_dir 列引入前建的 series 该列为 NULL,按 title 命中则回填并复用。
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM item WHERE library_id = ? AND type = 'series' \
         AND source_dir IS NULL AND title = ? LIMIT 1",
    )
    .bind(library_id)
    .bind(series_name)
    .fetch_optional(db.pool())
    .await?
    {
        sqlx::query("UPDATE item SET source_dir = ?, updated_at = ? WHERE id = ?")
            .bind(series_dir)
            .bind(&now)
            .bind(id)
            .execute(db.pool())
            .await
            .context("回填 series source_dir 失败")?;
        return Ok(id);
    }

    let id = insert::insert_returning_id(
        db.pool(),
        db.dialect(),
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         source_dir, created_at, updated_at) \
         VALUES ('series', NULL, $1, 'pending', $2, $3, $4, $5) RETURNING id",
        "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
         source_dir, created_at, updated_at) \
         VALUES ('series', NULL, ?, 'pending', ?, ?, ?, ?)",
        |q| {
            q.bind(library_id)
                .bind(series_name)
                .bind(series_dir)
                .bind(&now)
                .bind(&now)
        },
    )
    .await
    .context("插入 series item 失败")?;
    Ok(id)
}

/// 合并更新 item 元数据（COALESCE 语义：仅填充非空字段，不覆盖已有值）。
///
/// `metadata.runtime` 是 NFO 分钟数，落库前换算为秒；数据库错误向上返回，由扫描
/// 调用方决定是否降级。
pub async fn update_item_meta(db: &Db, id: i64, metadata: &ItemMetadata<'_>) -> Result<()> {
    let now = emrs_core::emby::format_time_now();
    // NFO `<runtime>` 是分钟，DB 约定存秒（×60，与 TMDB 刮削路径一致）。
    let runtime_secs = metadata.runtime.map(|m| m * 60);
    let sort = crate::scanner::sort_title(metadata.title);
    sqlx::query(
        "UPDATE item SET \
         description = COALESCE(?, description), \
         date_air = COALESCE(?, date_air), \
         tmdb_id = COALESCE(?, tmdb_id), \
         imdb_id = COALESCE(?, imdb_id), \
         tvdb_id = COALESCE(?, tvdb_id), \
         runtime = COALESCE(?, runtime), \
         production_year = COALESCE(?, production_year), \
         sort_title = COALESCE(?, sort_title), \
         tagline = COALESCE(?, tagline), \
         status = COALESCE(?, status), \
         official_rating = COALESCE(?, official_rating), \
         community_rating = COALESCE(?, community_rating), \
         updated_at = ? WHERE id = ?",
    )
    .bind(metadata.description)
    .bind(metadata.date_air)
    .bind(metadata.tmdb_id)
    .bind(metadata.imdb_id)
    .bind(metadata.tvdb_id)
    .bind(runtime_secs)
    .bind(metadata.year.map(i64::from))
    .bind(sort.as_str())
    .bind(metadata.tagline)
    .bind(metadata.status)
    .bind(metadata.official_rating)
    .bind(metadata.community_rating)
    .bind(&now)
    .bind(id)
    .execute(db.pool())
    .await
    .context("更新 item 元数据失败")?;
    Ok(())
}

/// 幂等写入外挂字幕：同 `media_source_id` + `path` 已存在时只同步强制标记。
pub async fn upsert_external_subtitle(
    db: &Db,
    media_source_id: i64,
    codec: &str,
    display_title: &str,
    is_forced: bool,
    path: &str,
    now: &str,
) -> Result<()> {
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM external_subtitle WHERE media_source_id = ? AND path = ? LIMIT 1",
    )
    .bind(media_source_id)
    .bind(path)
    .fetch_optional(db.pool())
    .await
    .context("查询外挂字幕失败")?;
    if let Some(id) = existing {
        sqlx::query("UPDATE external_subtitle SET is_forced = ?, updated_at = ? WHERE id = ?")
            .bind(is_forced as i64)
            .bind(now)
            .bind(id)
            .execute(db.pool())
            .await
            .context("更新外挂字幕强制标记失败")?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO external_subtitle (media_source_id, codec, display_title, \
         is_forced, path, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(media_source_id)
    .bind(codec)
    .bind(display_title)
    .bind(is_forced as i64)
    .bind(path)
    .bind(now)
    .bind(now)
    .execute(db.pool())
    .await
    .context("插入外挂字幕失败")?;
    Ok(())
}

/// 转义 LIKE 通配符（统一用 `!` 作 ESCAPE，规避 MySQL/PG 反斜杠差异）。
fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(ch);
    }
    out
}

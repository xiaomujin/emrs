//! 扫描来源身份读写：`media_source.origin_*` 指纹匹配、旧目标回退、原地刷新与追加。
//!
//! 来源是实际扫描到的本地视频或 `.strm` 文件（规范路径 + mtime 纳秒 + 大小）；播放目标是
//! 本地视频路径或 `.strm` 解析出的 URL（`protocol` / `path` / `remote_path`）。匹配优先同库
//! `origin_path`；仅旧库 `origin_path IS NULL` 的行才按旧播放目标回退并回填来源。来源文件
//! 不变时不写源；被替换或目标变化时用单条 UPDATE 原地刷新并复位旧探测信息，保留 uuid、
//! 条目归属与用户数据。新源总是追加，绝不按 `item_id` 删除其它来源。

use anyhow::{Context, Result};

use super::insert;
use crate::db::Db;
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

/// 电影识别键：优先 NFO，其次文件名 provider/年份（由调用方合并后传入）。
#[derive(Debug, Clone, Default)]
pub struct MovieIdentity {
    pub title: String,
    pub year: Option<i32>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<String>,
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
    let status = scanned.target.initial_status();
    insert::insert_returning_id(
        db.pool(),
        db.dialect(),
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

/// 新建电影条目并落年份与 provider id，返回本次真实自增 id。
pub async fn insert_movie(
    db: &Db,
    library_id: i64,
    identity: &MovieIdentity,
    now: &str,
) -> Result<i64> {
    let year = identity.year.map(i64::from);
    insert::insert_returning_id(
        db.pool(),
        db.dialect(),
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

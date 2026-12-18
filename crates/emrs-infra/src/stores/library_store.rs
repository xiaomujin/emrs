//! 媒体库 + library_path 聚合查询。
//!
//! 媒体库行 + CollectionType 直接读 `library.collection_type` 字段，
//! 由管理员在创建/编辑库时设置，默认 `"tvshows"`。
//!
//! 合法值参见 [`COLLECTION_TYPES`] 与 [`is_valid_collection_type`]。

pub mod tree;

use std::collections::HashMap;

use anyhow::{Context, Result};

use super::{LibraryView, insert};
use crate::db::Db;

/// 管理端扫描入队所需的媒体库标识（id + 展示名）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScanLibraryRow {
    /// 媒体库 id。
    pub id: i64,
    /// 媒体库名称（扫描批次 summary.roots 的展示值）。
    pub name: String,
}

/// 管理端单库视图：库基础信息及全部挂载点。
#[derive(Debug, Clone)]
pub struct LibraryWithPaths {
    /// 媒体库基础字段。
    pub library: LibraryView,
    /// 挂载点路径（按 `sort_order, id` 升序）。
    pub paths: Vec<String>,
}

/// 批量查询挂载点时使用的具名行（library_id → path 归属）。
#[derive(sqlx::FromRow)]
struct LibraryPathRow {
    library_id: i64,
    path: String,
}

/// 列出至少绑定了一个挂载点的媒体库（按 id 升序），供扫描批次按库创建任务。
pub async fn list_scan_libraries(db: &Db) -> Result<Vec<ScanLibraryRow>> {
    sqlx::query_as::<_, ScanLibraryRow>(
        "SELECT l.id, l.name FROM library l \
         WHERE EXISTS (SELECT 1 FROM library_path lp WHERE lp.library_id = l.id) \
         ORDER BY l.id",
    )
    .fetch_all(db.pool())
    .await
    .context("查询可扫描媒体库失败")
}

/// 按已登记的挂载点精确路径查询所属媒体库；未登记返回 None。
pub async fn find_scan_library_by_path(db: &Db, path: &str) -> Result<Option<ScanLibraryRow>> {
    sqlx::query_as::<_, ScanLibraryRow>(
        "SELECT l.id, l.name FROM library l \
         JOIN library_path lp ON lp.library_id = l.id \
         WHERE lp.path = ? LIMIT 1",
    )
    .bind(path)
    .fetch_optional(db.pool())
    .await
    .context("按路径查询可扫描媒体库失败")
}

/// 合法 CollectionType 值列表（按 Emby 协议定义）。
pub const COLLECTION_TYPES: &[&str] = &[
    "movies",
    "tvshows",
    "music",
    "musicvideos",
    "homevideos",
    "games",
    "books",
    "livetv",
    "channels",
    "boxsets",
    "mixed",
    "audiobooks",
    "playlists",
];

/// 校验字符串是否为合法 CollectionType 值。
pub fn is_valid_collection_type(s: &str) -> bool {
    COLLECTION_TYPES.contains(&s)
}

/// 查询所有媒体库（Emby `/Users/{id}/Views` 的数据源）。
///
/// 直接返回库名称/创建时间/collection_type，不再伪造 ItemRow。
/// 库数即总数，不再做无意义的 `LIMIT`/`COUNT`。
pub async fn list_libraries(db: &Db) -> Result<Vec<LibraryView>> {
    let rows = sqlx::query_as::<_, LibraryView>(
        "SELECT id, name, created_at, updated_at, collection_type \
         FROM library \
         ORDER BY name",
    )
    .fetch_all(db.pool())
    .await
    .context("query libraries")?;

    Ok(rows)
}

/// 批量查询全部挂载点并按库分组（每库按 `sort_order, id` 升序）。
///
/// 用于管理端列表一次批取全部路径，避免逐库查询的 N+1；数据库失败返回错误。
async fn paths_by_library(db: &Db) -> Result<HashMap<i64, Vec<String>>> {
    let rows = sqlx::query_as::<_, LibraryPathRow>(
        "SELECT library_id, path FROM library_path ORDER BY library_id, sort_order, id",
    )
    .fetch_all(db.pool())
    .await
    .context("查询全部媒体库挂载点失败")?;
    let mut map: HashMap<i64, Vec<String>> = HashMap::new();
    for row in rows {
        map.entry(row.library_id).or_default().push(row.path);
    }
    Ok(map)
}

/// 管理端列出全部媒体库及挂载点（库按 id 升序，路径按 `sort_order, id` 升序）。
///
/// 一次查询库、一次批取全部挂载点；任一查询失败整体返回错误，不用空列表掩盖
/// 数据库异常。
pub async fn list_libraries_with_paths(db: &Db) -> Result<Vec<LibraryWithPaths>> {
    let libraries = sqlx::query_as::<_, LibraryView>(
        "SELECT id, name, created_at, updated_at, collection_type \
         FROM library ORDER BY id",
    )
    .fetch_all(db.pool())
    .await
    .context("查询管理端媒体库列表失败")?;
    let mut paths = paths_by_library(db).await?;
    let mut out = Vec::with_capacity(libraries.len());
    for library in libraries {
        let paths = paths.remove(&library.id).unwrap_or_default();
        out.push(LibraryWithPaths { library, paths });
    }
    Ok(out)
}

/// 按 id 查询单个媒体库及其全部挂载点；库不存在时返回 `None`。
///
/// 库存在但挂载点查询失败时返回错误，不把失败伪装为空路径列表。
pub async fn get_library_with_paths(db: &Db, id: i64) -> Result<Option<LibraryWithPaths>> {
    let library = sqlx::query_as::<_, LibraryView>(
        "SELECT id, name, created_at, updated_at, collection_type \
         FROM library WHERE id = ? LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await
    .context("查询媒体库详情失败")?;
    let Some(library) = library else {
        return Ok(None);
    };
    let paths = paths_of_library(db, id).await?;
    Ok(Some(LibraryWithPaths { library, paths }))
}

/// 按已归一化的挂载点路径查询所属媒体库 id；未命中返回 `None`。
///
/// 供 admin 建库前做单路径去重（同路径库已存在则直接返回已有 id）。
pub async fn find_id_by_path(db: &Db, path: &str) -> Result<Option<i64>> {
    let id = sqlx::query_scalar::<_, i64>(
        "SELECT lp.library_id FROM library_path lp \
         JOIN library l ON l.id = lp.library_id \
         WHERE lp.path = ? LIMIT 1",
    )
    .bind(path)
    .fetch_optional(db.pool())
    .await
    .context("按路径查询媒体库失败")?;
    Ok(id)
}

/// 在事务内写入一批 local 挂载点（按列表顺序赋 sort_order）。
async fn insert_paths_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    library_id: i64,
    paths: &[String],
    now: &str,
) -> Result<()> {
    for (i, path) in paths.iter().enumerate() {
        sqlx::query(
            "INSERT INTO library_path \
             (library_id, path, path_type, sort_order, created_at, updated_at) \
             VALUES (?, ?, 'local', ?, ?, ?)",
        )
        .bind(library_id)
        .bind(path)
        .bind(i as i64)
        .bind(now)
        .bind(now)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入媒体库路径失败: {path}"))?;
    }
    Ok(())
}

/// 按路径获取或创建媒体库：`library` + `library_path` 的原子 get-or-create。
///
/// 命中已有 `library_path.path` → 返回其 `library_id`，**绝不改名**（库名由 admin
/// 建库时设定，扫描只入库条目，不得用文件夹 basename 覆盖）。未命中 → 在单事务内
/// 以 `name` 新建 library（CLI / watch / 手输路径首次扫描的兜底命名）+ 一条
/// library_path；任一步失败整笔回滚，不留下没有挂载点的孤儿库。
/// `path_type`：`http(s)://` → `"strm"`，否则 `"local"`。
///
/// 全仓唯一一处对 `library` / `library_path` 的写入（I1 单一写者）。
pub async fn get_or_create_by_path(db: &Db, name: &str, path: &str) -> Result<i64> {
    let now = emrs_core::emby::format_time_now();
    let mut tx = db
        .pool()
        .begin()
        .await
        .context("开启媒体库 get-or-create 事务失败")?;

    let existing_lib_id: Option<i64> =
        sqlx::query_scalar("SELECT library_id FROM library_path WHERE path = ? LIMIT 1")
            .bind(path)
            .fetch_optional(&mut *tx)
            .await
            .context("查询媒体库路径失败")?;
    if let Some(lib_id) = existing_lib_id {
        // 只读命中：事务离开作用域自动回滚。
        return Ok(lib_id);
    }

    let lib_id = insert::insert_returning_id(
        &mut *tx,
        db.dialect(),
        "INSERT INTO library (name, created_at, updated_at) VALUES ($1, $2, $3) RETURNING id",
        "INSERT INTO library (name, created_at, updated_at) VALUES (?, ?, ?)",
        |q| q.bind(name).bind(&now).bind(&now),
    )
    .await
    .context("插入媒体库失败")?;

    let path_type = if path.starts_with("http://") || path.starts_with("https://") {
        "strm"
    } else {
        "local"
    };
    sqlx::query(
        "INSERT INTO library_path \
         (library_id, path, path_type, sort_order, created_at, updated_at) \
         VALUES (?, ?, ?, 0, ?, ?)",
    )
    .bind(lib_id)
    .bind(path)
    .bind(path_type)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .context("绑定媒体库路径失败")?;

    tx.commit()
        .await
        .context("提交媒体库 get-or-create 事务失败")?;
    Ok(lib_id)
}

/// 在单事务内创建媒体库并绑定全部挂载点（统一 `local`）。
///
/// `collection_type` 与 `paths` 由调用方（admin handler）先校验/归一化去重；成功
/// 返回本次插入的库 id，任一 SQL 失败返回错误且整体回滚。
pub async fn create_with_paths(
    db: &Db,
    name: &str,
    collection_type: &str,
    paths: &[String],
) -> Result<i64> {
    let now = emrs_core::emby::format_time_now();
    let mut tx = db.pool().begin().await.context("开启建库事务失败")?;
    let id = insert::insert_returning_id(
        &mut *tx,
        db.dialect(),
        "INSERT INTO library (name, collection_type, created_at, updated_at) \
         VALUES ($1, $2, $3, $4) RETURNING id",
        "INSERT INTO library (name, collection_type, created_at, updated_at) \
         VALUES (?, ?, ?, ?)",
        |q| q.bind(name).bind(collection_type).bind(&now).bind(&now),
    )
    .await
    .context("插入媒体库失败")?;
    insert_paths_tx(&mut tx, id, paths, &now).await?;
    tx.commit().await.context("提交建库事务失败")?;
    Ok(id)
}

/// 在单事务内更新媒体库名称/类型并全量重设挂载点。
///
/// `collection_type` 为 `None` 时保留原值；库不存在返回 `Ok(false)`；任何 SQL 失败
/// 返回错误并回滚（名称、类型、原挂载点都保持更新前状态）。
pub async fn update_with_paths(
    db: &Db,
    id: i64,
    name: &str,
    collection_type: Option<&str>,
    paths: &[String],
) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let mut tx = db.pool().begin().await.context("开启更新媒体库事务失败")?;
    let r = sqlx::query(
        "UPDATE library SET name = ?, collection_type = COALESCE(?, collection_type), \
         updated_at = ? WHERE id = ?",
    )
    .bind(name)
    .bind(collection_type)
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await
    .context("更新媒体库失败")?;
    if r.rows_affected() == 0 {
        // 库不存在：无写入，返回时自动回滚。
        return Ok(false);
    }
    sqlx::query("DELETE FROM library_path WHERE library_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .context("清空媒体库挂载点失败")?;
    insert_paths_tx(&mut tx, id, paths, &now).await?;
    tx.commit().await.context("提交更新媒体库事务失败")?;
    Ok(true)
}

/// 物理删除媒体库及其全部关联数据（单事务级联）。
///
/// 级联顺序：external_subtitle → media_source → item_genre/item_people/item_studio/
/// item_tag/item_image/user_item_data → item → library_path → scan_job → library。
/// 任一语句失败整个事务回滚并返回错误；最终删除未命中任何行时返回 `Ok(false)`。
pub async fn delete_library(db: &Db, id: i64) -> Result<bool> {
    let mut tx = db.pool().begin().await.context("开启删除媒体库事务失败")?;
    let cascade = [
        (
            "DELETE FROM external_subtitle WHERE media_source_id IN \
             (SELECT id FROM media_source WHERE item_id IN (SELECT id FROM item WHERE library_id = ?))",
            "删除 media_source 外挂字幕失败",
        ),
        (
            "DELETE FROM media_source WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 media_source 失败",
        ),
        (
            "DELETE FROM item_genre WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 item_genre 关联失败",
        ),
        (
            "DELETE FROM item_people WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 item_people 关联失败",
        ),
        (
            "DELETE FROM item_studio WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 item_studio 关联失败",
        ),
        (
            "DELETE FROM item_tag WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 item_tag 关联失败",
        ),
        (
            "DELETE FROM item_image WHERE parent_type = 'item' AND parent_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 item_image 失败",
        ),
        (
            "DELETE FROM user_item_data WHERE item_id IN \
             (SELECT id FROM item WHERE library_id = ?)",
            "删除 user_item_data 失败",
        ),
        ("DELETE FROM item WHERE library_id = ?", "删除 item 失败"),
        (
            "DELETE FROM library_path WHERE library_id = ?",
            "删除 library_path 失败",
        ),
        (
            "DELETE FROM scan_job WHERE library_id = ?",
            "删除 scan_job 失败",
        ),
    ];
    for (sql, label) in cascade {
        sqlx::query(sql)
            .bind(id)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("删除媒体库级联失败：{label}"))?;
    }
    let result = sqlx::query("DELETE FROM library WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .context("删除 library 失败")?;
    tx.commit().await.context("提交删除媒体库事务失败")?;
    Ok(result.rows_affected() > 0)
}

/// 查询指定库的全部扫描路径（`library_path.path`，按 `sort_order, id` 升序）。
///
/// 数据库查询失败时返回错误，由调用方决定跳过本轮或向上上报；管理端单库详情也
/// 复用此排序，批量列表走 [`list_libraries_with_paths`] 的批取。
pub async fn paths_of_library(db: &Db, library_id: i64) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT path FROM library_path WHERE library_id = ? ORDER BY sort_order, id",
    )
    .bind(library_id)
    .fetch_all(db.pool())
    .await
    .context("查询媒体库路径失败")?;
    Ok(rows)
}

/// 查询全部媒体库已登记的不同挂载点路径（供目录监听缺省根使用）。
///
/// 数据库查询失败时返回错误，不能以空列表让调用方误判为“尚未创建媒体库”。
pub async fn list_distinct_paths(db: &Db) -> Result<Vec<String>> {
    sqlx::query_scalar::<_, String>("SELECT DISTINCT lp.path FROM library_path lp")
        .fetch_all(db.pool())
        .await
        .context("查询全部媒体库挂载点失败")
}

/// 按路径定位媒体库 id：canonicalize → 归一化 → 查 `library_path`，
/// 未命中则回退 [`get_or_create_by_path`]（以目录 basename 兜底命名）。
///
/// 原 `Scanner::library_id_for_path` 的 store 侧归属（watcher 入队与
/// ScanStage 共用；I1：library/library_path 写路径仍只经本模块）。
pub async fn library_id_for_path(db: &Db, path: &std::path::Path) -> Result<i64> {
    let canonical =
        std::fs::canonicalize(path).with_context(|| format!("无法解析路径: {}", path.display()))?;
    let path_str = crate::scanner::normalize_canonical_path(&canonical);

    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT lp.library_id FROM library_path lp \
         JOIN library l ON l.id = lp.library_id \
         WHERE lp.path = ? LIMIT 1",
    )
    .bind(&path_str)
    .fetch_optional(db.pool())
    .await?
    {
        return Ok(id);
    }

    let library_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "Library".to_string());
    get_or_create_by_path(db, &library_name, &path_str).await
}

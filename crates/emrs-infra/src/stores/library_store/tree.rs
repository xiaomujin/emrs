//! 管理端媒体树单层查询：库顶层、季、集与各集首源展示字段。
//!
//! SQL 全部归 infra 层：使用 `?` 占位符，不用 `||` 拼接；`is_virtual` 按 i64 读取，
//! 由 HTTP 层转换成布尔值。查询错误一律向上返回，不伪装成空结果。

use std::collections::HashMap;

use anyhow::{Context, Result};

use crate::db::Db;

/// 媒体库顶层节点（movie/series）的具名行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TreeRootItemRow {
    /// 条目 id。
    pub id: i64,
    /// 条目标题。
    pub title: String,
    /// 条目类型（movie/series）。
    pub item_type: String,
}

/// 剧集下季节点的具名行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TreeSeasonRow {
    /// 季条目 id。
    pub id: i64,
    /// 季标题。
    pub title: String,
    /// 季号。
    pub season_number: Option<i64>,
    /// 虚拟季标记（1 为虚拟）。
    pub is_virtual: i64,
}

/// 季下单集节点的具名行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TreeEpisodeRow {
    /// 单集条目 id。
    pub id: i64,
    /// 单集标题。
    pub title: String,
    /// 集号。
    pub episode_number: Option<i64>,
    /// 虚拟集标记（1 为虚拟）。
    pub is_virtual: i64,
}

/// 媒体树单集首源展示字段的具名行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TreeMediaRow {
    /// 所属单集 id。
    pub item_id: i64,
    /// 媒体源名称。
    pub name: Option<String>,
    /// 协议归一后的路径类型（local/strm/webdav 等）。
    pub path_type: Option<String>,
    /// 展示路径：`COALESCE(path, remote_path)`。
    pub path_url: Option<String>,
}

/// 查询媒体库顶层条目（movie/series），按标题排序。
///
/// 数据库查询失败时返回错误。
pub async fn list_root_items(db: &Db, library_id: i64) -> Result<Vec<TreeRootItemRow>> {
    sqlx::query_as::<_, TreeRootItemRow>(
        "SELECT id, title, type AS item_type FROM item \
         WHERE library_id = ? AND type IN ('movie','series') ORDER BY title",
    )
    .bind(library_id)
    .fetch_all(db.pool())
    .await
    .context("查询媒体树库顶层失败")
}

/// 查询指定条目类型；条目不存在返回 `None`。
///
/// 数据库查询失败时返回错误，由调用方与“无子级”区分。
pub async fn parent_item_type(db: &Db, item_id: i64) -> Result<Option<String>> {
    sqlx::query_scalar::<_, String>("SELECT type FROM item WHERE id = ? LIMIT 1")
        .bind(item_id)
        .fetch_optional(db.pool())
        .await
        .context("查询媒体树父节点类型失败")
}

/// 查询剧集下的全部季（按季号、id 升序）。
///
/// 数据库查询失败时返回错误。
pub async fn list_seasons(db: &Db, series_id: i64) -> Result<Vec<TreeSeasonRow>> {
    sqlx::query_as::<_, TreeSeasonRow>(
        "SELECT id, title, season_number, is_virtual FROM item \
         WHERE parent_id = ? AND type = 'season' ORDER BY season_number, id",
    )
    .bind(series_id)
    .fetch_all(db.pool())
    .await
    .context("查询媒体树季节点失败")
}

/// 查询季下的全部单集（按集号、id 升序）。
///
/// 数据库查询失败时返回错误。
pub async fn list_episodes(db: &Db, season_id: i64) -> Result<Vec<TreeEpisodeRow>> {
    sqlx::query_as::<_, TreeEpisodeRow>(
        "SELECT id, title, episode_number, is_virtual FROM item \
         WHERE parent_id = ? AND type = 'episode' ORDER BY episode_number, id",
    )
    .bind(season_id)
    .fetch_all(db.pool())
    .await
    .context("查询媒体树单集节点失败")
}

/// 批取一批 episode 的首个 `media_source`（同 item 下 id 最小者）的展示字段。
///
/// 返回 `item_id → 具名媒体行`。`path_type` 复刻协议归一
/// （file→local / strm→strm / webdavs→webdav）；`path_url` = `COALESCE(path, remote_path)`。
/// 空输入直接返回空 map，不查询数据库；数据库查询失败时返回错误。
pub async fn first_media_by_items(db: &Db, item_ids: &[i64]) -> Result<HashMap<i64, TreeMediaRow>> {
    let mut out = HashMap::new();
    if item_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", item_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT item_id, name, \
                CASE protocol WHEN 'file' THEN 'local' WHEN 'strm' THEN 'strm' \
                              WHEN 'webdavs' THEN 'webdav' ELSE protocol END AS path_type, \
                COALESCE(path, remote_path) AS path_url \
         FROM media_source WHERE item_id IN ({placeholders}) ORDER BY item_id, id"
    );
    let mut q = sqlx::query_as::<_, TreeMediaRow>(&sql);
    for id in item_ids {
        q = q.bind(id);
    }
    let rows = q
        .fetch_all(db.pool())
        .await
        .context("查询媒体树单集首源失败")?;
    for row in rows {
        // 已按 item_id, id 升序，保留首源（id 最小）。
        out.entry(row.item_id).or_insert(row);
    }
    Ok(out)
}

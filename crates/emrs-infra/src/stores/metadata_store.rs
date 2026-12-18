//! 刮削元数据落库：剧集子项的季/集同步、虚拟季查询与共享刮削前置检查。
//!
//! 电影/剧集主字段和写租约的 SQL 已由 [`super::scrape_store`] 属主；图片仍由
//! [`super::image_store`] 属主，人物写路径归 [`super::taxonomy_store`]。这里只承接
//! 原先散落在 `scanner/scrape.rs` 的剧集树读写，保持各表写入只有一个所属 store。

use anyhow::{Context, Result};

use crate::db::Db;

pub mod tv;

/// `item` 是否已有非空 `tmdb_id`。
///
/// 供电影与剧集刮削在请求 TMDB 前避免重复抓取；查询失败必须返回错误，不能把
/// 数据库故障当成"没有 ID"后继续覆盖。
///
/// # Errors
///
/// 查询 `item` 失败时返回错误。
pub async fn has_tmdb_id(db: &Db, item_id: i64) -> Result<bool> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT tmdb_id FROM item WHERE id = ? AND tmdb_id IS NOT NULL AND tmdb_id != ''",
    )
    .bind(item_id)
    .fetch_optional(db.pool())
    .await
    .context("查询条目已有 TMDB ID 失败")?;
    Ok(row.flatten().is_some())
}

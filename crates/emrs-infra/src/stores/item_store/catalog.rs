//! 统一条目列表查询：同一份过滤条件与绑定参数同时生成 COUNT 与分页行 SQL。
//!
//! 所有筛选维度在同一个 WHERE 中取交集；类型/库/收藏/已看/搜索/标签/人员/工作室/
//! 类型/ID 集合不再各自分流，因而组合条件不会被某一分支覆盖。

use anyhow::{Context, Result};
use emrs_core::query::{ItemQuery, ItemSortBy, MAX_LIMIT, SortOrder, normalize_search_term};

use super::{FOLDER_COLS, ItemRow, ItemsResult};
use crate::db::Db;

/// 统一查询中按 WHERE 出现顺序绑定的参数值。
#[derive(Debug, Clone)]
enum SqlParam {
    Int(i64),
    Text(String),
}

/// 追加 `count` 个逗号分隔的 `?` 占位符。
fn push_placeholders(sql: &mut String, count: usize) {
    for index in 0..count {
        if index > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
    }
}

/// 追加 `column IN (?, ...)` 过滤并登记对应整数参数。
fn push_in_filter(sql: &mut String, params: &mut Vec<SqlParam>, column: &str, values: &[i64]) {
    if values.is_empty() {
        return;
    }
    sql.push_str(" AND ");
    sql.push_str(column);
    sql.push_str(" IN (");
    push_placeholders(sql, values.len());
    sql.push(')');
    params.extend(values.iter().copied().map(SqlParam::Int));
}

/// 追加 `EXISTS (SELECT 1 FROM {table} ... IN (...))` 过滤（同一维度多值为任一命中）。
fn push_exists_filter(
    sql: &mut String,
    params: &mut Vec<SqlParam>,
    table: &str,
    id_column: &str,
    values: &[i64],
) {
    if values.is_empty() {
        return;
    }
    sql.push_str(" AND EXISTS (SELECT 1 FROM ");
    sql.push_str(table);
    sql.push_str(" rel WHERE rel.item_id = i.id AND rel.");
    sql.push_str(id_column);
    sql.push_str(" IN (");
    push_placeholders(sql, values.len());
    sql.push_str("))");
    params.extend(values.iter().copied().map(SqlParam::Int));
}

/// 生成过滤 WHERE 子句与按占位符顺序排列的绑定参数。
///
/// 过滤仅在 `WHERE` 中引用 `i.*` / `uid.*`；`uid` 的联结参数（`user_id`）由调用方先绑定。
fn build_filter(query: &ItemQuery) -> (String, Vec<SqlParam>) {
    let mut sql = String::from(" WHERE 1=1");
    let mut params = Vec::new();
    if !query.item_types.is_empty() {
        sql.push_str(" AND i.type IN (");
        push_placeholders(&mut sql, query.item_types.len());
        sql.push(')');
        params.extend(
            query
                .item_types
                .iter()
                .map(|ty| SqlParam::Text(ty.as_db_str().to_owned())),
        );
    }
    if let Some(library_id) = query.library_id {
        sql.push_str(" AND i.library_id = ?");
        params.push(SqlParam::Int(library_id));
    }
    if query.is_favorite {
        sql.push_str(" AND uid.is_favorite = TRUE");
    }
    match query.is_played {
        Some(true) => sql.push_str(" AND uid.played = TRUE"),
        Some(false) => sql.push_str(" AND (uid.played IS NULL OR uid.played = FALSE)"),
        None => {}
    }
    if let Some(term) = normalize_search_term(query.search_term.as_deref()) {
        sql.push_str(" AND LOWER(i.title) LIKE LOWER(?)");
        params.push(SqlParam::Text(format!("%{term}%")));
    }
    for tag in query.tags.iter().filter(|tag| !tag.is_empty()) {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM item_tag itt JOIN tag t ON t.id = itt.tag_id \
             WHERE itt.item_id = i.id AND t.name = ?)",
        );
        params.push(SqlParam::Text(tag.clone()));
    }
    push_exists_filter(
        &mut sql,
        &mut params,
        "item_people",
        "people_id",
        &query.person_ids,
    );
    push_exists_filter(
        &mut sql,
        &mut params,
        "item_studio",
        "studio_id",
        &query.studio_ids,
    );
    push_exists_filter(
        &mut sql,
        &mut params,
        "item_genre",
        "genre_id",
        &query.genre_ids,
    );
    push_in_filter(&mut sql, &mut params, "i.id", &query.list_item_ids);
    push_in_filter(&mut sql, &mut params, "i.id", &query.ids);
    (sql, params)
}

/// 排序字段 → SQL 表达式（解析阶段已把未知值回退为 [`ItemSortBy::Title`]）。
fn order_expression(sort_by: ItemSortBy) -> &'static str {
    match sort_by {
        ItemSortBy::Title => "i.title",
        ItemSortBy::SortName => "COALESCE(i.sort_title, i.title)",
        ItemSortBy::DateCreated => "i.created_at",
        ItemSortBy::PremiereDate => "i.date_air",
        ItemSortBy::CommunityRating => "COALESCE(i.community_rating, 0)",
    }
}

/// 统一列表查询：按 [`ItemQuery`] 的筛选条件同时执行 COUNT 与分页行查询，
/// 并用父模块的 [`super::assemble_item_rows`] 批取补全当前页的媒体列与季/剧父链。
///
/// - 两个查询共用同一 `WHERE` 子句与参数列表，绑定顺序一致，不会漏绑或错位；
/// - 排序总以 `i.id ASC` 打破平局，保证跨页稳定；
/// - `Limit` 夹在 `0..=MAX_LIMIT`，`StartIndex` 取非负；
/// - 当前页为空（越界/零页大小）时仍返回过滤后的真实总数；
/// - 补全只针对当前页且在应用层批量组装（无逐行 N+1）；空页直接跳过组装。
///
/// # Errors
/// 数据库查询失败时返回带上下文的错误。
pub async fn query_items(db: &Db, query: &ItemQuery) -> Result<ItemsResult> {
    let (where_sql, params) = build_filter(query);
    let limit = query.limit.clamp(0, MAX_LIMIT);
    let start = query.start.max(0);
    let from_sql =
        " FROM item i LEFT JOIN user_item_data uid ON uid.item_id = i.id AND uid.user_id = ?";

    let count_sql = format!("SELECT COUNT(*){from_sql}{where_sql}");
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql).bind(query.user_id);
    for param in &params {
        count_q = match param {
            SqlParam::Int(value) => count_q.bind(*value),
            SqlParam::Text(value) => count_q.bind(value.as_str()),
        };
    }
    let total = count_q.fetch_one(db.pool()).await.context("count items")?;

    let direction = match query.sort_order {
        SortOrder::Ascending => "ASC",
        SortOrder::Descending => "DESC",
    };
    let rows_sql = format!(
        "SELECT {FOLDER_COLS}{from_sql}{where_sql} ORDER BY {} {direction}, i.id ASC LIMIT ? OFFSET ?",
        order_expression(query.sort_by)
    );
    let mut rows_q = sqlx::query_as::<_, ItemRow>(&rows_sql).bind(query.user_id);
    for param in &params {
        rows_q = match param {
            SqlParam::Int(value) => rows_q.bind(*value),
            SqlParam::Text(value) => rows_q.bind(value.as_str()),
        };
    }
    let mut items = rows_q
        .bind(limit)
        .bind(start)
        .fetch_all(db.pool())
        .await
        .context("query items")?;
    super::assemble_item_rows(db, &mut items).await?;
    Ok(ItemsResult { items, total })
}

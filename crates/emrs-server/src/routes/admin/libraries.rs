//! 库管理 + 媒体管理 + 人工裁决/手动识别端点。

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use emrs_infra::scanner::normalize_canonical_path;
use emrs_infra::stores::library_store;
use emrs_infra::stores::scrape_store;

use crate::state::AppState;

#[derive(Deserialize)]
pub(super) struct LibraryInput {
    name: String,
    /// 同一媒体库的多个物理挂载点（至少一个）。
    #[serde(default)]
    paths: Vec<String>,
    collection_type: Option<String>,
}

/// 归一化库路径：与扫描器 [`Scanner::scan_path`] 保持一致——canonicalize 后剥掉
/// Windows verbatim 前缀（`\\?\` / `\\?\UNC\`）并统一正斜杠，避免存成 `//?/D:/...`
/// 这种异常形式；canonicalize 失败（路径暂不存在）时退化为反斜杠转正斜杠，保证去重可比。
///
/// 异步：`tokio::fs::canonicalize` 内部走 spawn_blocking，避免在 axum handler 中
/// 同步阻塞 tokio worker（慢盘/网络挂载时尤为关键）。
async fn normalize_library_path(path: &str) -> String {
    let p = path.trim();
    match tokio::fs::canonicalize(p).await {
        Ok(c) => normalize_canonical_path(&c),
        Err(_) => p.replace('\\', "/"),
    }
}

/// 解析有效原始路径列表：逐项去首尾空白并丢弃空串。不做归一化
/// （归一化统一交给 [`normalize_paths`]，那里按归一值去重）。
fn resolve_raw_paths(input: &LibraryInput) -> Vec<String> {
    input
        .paths
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// 逐个归一化并按归一值去重（保序）。返回归一化后的非空路径列表。
async fn normalize_paths(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for p in raw {
        let n = normalize_library_path(p).await;
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// GET /admin/libraries：列出所有库。
pub(super) async fn list_libraries(State(st): State<AppState>) -> Response {
    // 返回全部挂载点 paths（按 sort_order, id 排序）。
    // 一次批取所有 library_path 分组，避免逐库查询的 N+1。
    match library_store::list_libraries_with_paths(&st.db).await {
        Ok(list) => {
            let items: Vec<Value> = list
                .into_iter()
                .map(|entry| {
                    json!({
                        "id": entry.library.id,
                        "name": entry.library.name,
                        "paths": entry.paths,
                        "created_at": entry.library.created_at,
                        "collection_type": entry.library.collection_type,
                    })
                })
                .collect();
            axum::Json(json!({ "items": items })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "list_libraries failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// POST /admin/libraries：创建库。
pub(super) async fn create_library(
    State(st): State<AppState>,
    axum::extract::Json(body): axum::extract::Json<LibraryInput>,
) -> Response {
    let raw = resolve_raw_paths(&body);
    if body.name.is_empty() || raw.is_empty() {
        return (StatusCode::BAD_REQUEST, "name 和至少一个 path 不能为空").into_response();
    }
    if let Some(ct) = &body.collection_type
        && !library_store::is_valid_collection_type(ct)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("非法 collection_type: {ct}"),
        )
            .into_response();
    }
    let paths = normalize_paths(&raw).await;
    if paths.is_empty() {
        return (StatusCode::BAD_REQUEST, "路径非法（归一化后为空）").into_response();
    }

    // 单路径去重：同路径库已存在时直接返回已有 id（防重复建库导致扫描翻倍）。
    // 多路径新建不去重——用户显式声明一个新库的多挂载点，语义上应新建。
    if paths.len() == 1 {
        match library_store::find_id_by_path(&st.db, &paths[0]).await {
            Ok(Some(id)) => {
                return axum::Json(json!({ "id": id, "name": body.name, "existing": true }))
                    .into_response();
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = %e, "create_library existing lookup failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "创建失败").into_response();
            }
        }
    }

    // 建库与绑定全部挂载点在 library_store 的同一事务内完成，server 不再拼写 SQL。
    match library_store::create_with_paths(
        &st.db,
        &body.name,
        body.collection_type.as_deref().unwrap_or("tvshows"),
        &paths,
    )
    .await
    {
        Ok(id) => {
            axum::Json(json!({ "id": id, "name": body.name, "paths": paths })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "create_library failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "创建失败").into_response()
        }
    }
}

/// GET /admin/libraries/{id}：查单个库（含全部挂载点 paths）。
pub(super) async fn get_library(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match library_store::get_library_with_paths(&st.db, id).await {
        Ok(Some(entry)) => axum::Json(json!({
            "id": entry.library.id,
            "name": entry.library.name,
            "paths": entry.paths,
            "created_at": entry.library.created_at,
            "collection_type": entry.library.collection_type,
        }))
        .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "get_library failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// PUT /admin/libraries/{id}：更新库（名称/类型 + 全量重设挂载点集合）。
pub(super) async fn update_library(
    State(st): State<AppState>,
    Path(id): Path<i64>,
    axum::extract::Json(body): axum::extract::Json<LibraryInput>,
) -> Response {
    // 先校验（fail-fast，与 create_library 一致），再做路径 canonicalize。
    if body.name.is_empty() {
        return (StatusCode::BAD_REQUEST, "name 不能为空").into_response();
    }
    if let Some(ct) = &body.collection_type
        && !library_store::is_valid_collection_type(ct)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("非法 collection_type: {ct}"),
        )
            .into_response();
    }
    let raw = resolve_raw_paths(&body);
    if raw.is_empty() {
        return (StatusCode::BAD_REQUEST, "至少需要一个 path").into_response();
    }
    let paths = normalize_paths(&raw).await;
    if paths.is_empty() {
        return (StatusCode::BAD_REQUEST, "路径非法（归一化后为空）").into_response();
    }

    // 更新与全量重设挂载点走 library_store 的单事务；库不存在时返回 false → 404。
    match library_store::update_with_paths(
        &st.db,
        id,
        &body.name,
        body.collection_type.as_deref(),
        &paths,
    )
    .await
    {
        Ok(true) => StatusCode::OK.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "update_library failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// DELETE /admin/libraries/{id}：物理删除库及全部关联数据。
///
/// 级联清理（事务内）：external_subtitle → media_source → item 关联表/图片/
/// 用户进度 → item → library_path → scan_job → library。
pub(super) async fn delete_library(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match library_store::delete_library(&st.db, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "delete_library failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(Deserialize, Default)]
pub(super) struct TreeChildrenQuery {
    /// 展开某媒体库顶层（movie/series）。与 `parent_id` 二选一。
    library_id: Option<i64>,
    /// 展开某条目下一层（series→season / season→episode）。与 `library_id` 二选一。
    parent_id: Option<i64>,
}

/// 把一个树节点拼成统一 JSON。`media` 仅 episode 叶子有值（首源路径）。
/// `has_children` 由类型派生：series（有季）/ season（有集）可展开，movie/episode 为叶子。
fn tree_node(
    id: i64,
    title: String,
    item_type: &str,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    is_virtual: bool,
    media: Option<Value>,
) -> Value {
    let has_children = matches!(item_type, "series" | "season");
    json!({
        "id": id,
        "title": title,
        "type": item_type,
        "has_children": has_children,
        "season_number": season_number,
        "episode_number": episode_number,
        "is_virtual": is_virtual,
        "media": media,
    })
}

/// GET /admin/tree/children?library_id=N | ?parent_id=M：后台媒体树单层懒加载。
///
/// - `library_id` → 该库顶层条目（movie/series），series 可展开（`has_children`）。
/// - `parent_id` → 按父类型下钻：series→season 列表；season→episode 列表（批取首源路径）；
///   movie/episode/不存在 → 空。
///
/// 方言安全：SQL 统一在 [`library_store::tree`] 使用 `?` 占位符，不用 `||` 拼接、
/// `is_virtual` 按 i64 读再转 bool；这里只做节点 DTO 映射。
pub(super) async fn list_tree_children(
    State(st): State<AppState>,
    Query(q): Query<TreeChildrenQuery>,
) -> Response {
    // 分支 1：库顶层 movie/series。
    if let Some(lib) = q.library_id {
        let rows = match library_store::tree::list_root_items(&st.db, lib).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "list_tree_children(library) failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        let items: Vec<Value> = rows
            .into_iter()
            .map(|row| tree_node(row.id, row.title, &row.item_type, None, None, false, None))
            .collect();
        return axum::Json(json!({ "items": items })).into_response();
    }

    // 分支 2：按父条目下钻。
    let Some(parent) = q.parent_id else {
        return (
            StatusCode::BAD_REQUEST,
            "library_id 或 parent_id 必须提供其一",
        )
            .into_response();
    };
    let parent_type = match library_store::tree::parent_item_type(&st.db, parent).await {
        Ok(Some(t)) => t,
        Ok(None) => return axum::Json(json!({ "items": [] })).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "list_tree_children: query parent type failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    match parent_type.as_str() {
        "series" => {
            let rows = match library_store::tree::list_seasons(&st.db, parent).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!(error = %e, "list_tree_children(seasons) failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            let items: Vec<Value> = rows
                .into_iter()
                .map(|row| {
                    tree_node(
                        row.id,
                        row.title,
                        "season",
                        row.season_number,
                        None,
                        row.is_virtual == 1,
                        None,
                    )
                })
                .collect();
            axum::Json(json!({ "items": items })).into_response()
        }
        "season" => {
            let list = match library_store::tree::list_episodes(&st.db, parent).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!(error = %e, "list_tree_children(episodes) failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            // 单表 IN 批取各集首源（id 最小）路径，避免 N+1。
            let ep_ids: Vec<i64> = list.iter().map(|row| row.id).collect();
            let media_map = match library_store::tree::first_media_by_items(&st.db, &ep_ids).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::error!(error = %e, "list_tree_children(episode media) failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            let items: Vec<Value> = list
                .into_iter()
                .map(|row| {
                    let media = media_map.get(&row.id).map(|media| {
                        json!({
                            "name": &media.name,
                            "path_type": &media.path_type,
                            "path_url": &media.path_url,
                        })
                    });
                    tree_node(
                        row.id,
                        row.title,
                        "episode",
                        None,
                        row.episode_number,
                        row.is_virtual == 1,
                        media,
                    )
                })
                .collect();
            axum::Json(json!({ "items": items })).into_response()
        }
        // movie / episode 无 item 子级。
        _ => axum::Json(json!({ "items": [] })).into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct ItemsByStatusQuery {
    scrape_status: Option<String>,
}

/// GET /admin/library/items?scrape_status=none：列出指定状态的 item。
/// 状态词表：pending / scraping / scraped / none / failed。
pub(super) async fn list_items_by_scrape_status(
    State(st): State<AppState>,
    Query(q): Query<ItemsByStatusQuery>,
) -> Response {
    let status = q.scrape_status.as_deref().unwrap_or("pending");
    match scrape_store::list_items_by_status(&st.db, status).await {
        Ok(list) => {
            let items: Vec<Value> = list
                .into_iter()
                .map(|row| {
                    json!({
                        "id": row.id,
                        "title": row.title,
                        "type": row.item_type,
                        "scrape_status": row.scrape_status,
                        "tmdb_id": row.tmdb_id,
                    })
                })
                .collect();
            axum::Json(json!({ "items": items })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "list_items_by_scrape_status failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ManualIdentifyInput {
    tmdb_id: String,
    /// 指定后是否清除旧元数据（genre/people/studio 关联、图片与文本字段）。
    /// 默认 true——手动指定通常意味着旧匹配有误；传 false 保留全部旧关联仅换 ID。
    #[serde(default)]
    clear_metadata: Option<bool>,
}

/// POST /admin/library/items/{id}/identify：手动指定 tmdb_id（对齐设计方案 §手动指定）。
///
/// 仅接受正数 TMDB ID（非法返回 400 且不触碰任何数据）；清旧元数据与写入
/// `scrape_status='pending'`（attempts 归零）由 [`scrape_store::manual_identify`]
/// 在同一事务内提交，失败回滚并返回 500，只有提交成功后才唤醒 Scrape 阶段。
/// 仅 movie/series 可手动识别——季/集由父级派生，不接受直接指定（404）。
pub(super) async fn manual_identify_item(
    State(st): State<AppState>,
    Path(id): Path<i64>,
    axum::extract::Json(body): axum::extract::Json<ManualIdentifyInput>,
) -> Response {
    let Some(tmdb_id) = scrape_store::parse_positive_tmdb_id(&body.tmdb_id) else {
        return (StatusCode::BAD_REQUEST, "tmdb_id 必须为正数 TMDB ID").into_response();
    };
    match scrape_store::manual_identify(&st.db, id, tmdb_id, body.clear_metadata.unwrap_or(true))
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, item_id = id, "manual_identify_item failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    // 仅事务提交成功后唤醒 Scrape 阶段立即消费（按 TMDB ID 快路径）
    st.pipeline.notify_scrape();
    axum::Json(json!({
        "id": id,
        "tmdb_id": tmdb_id.to_string(),
        "scrape_status": "pending",
    }))
    .into_response()
}

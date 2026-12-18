//! Sessions 域：`/Sessions` 命名空间统一归口。
//!
//! - `GET /Sessions`：当前用户、当前设备仍在活跃上报中的播放会话（内存活动表过滤，不展示历史未完成条目）。
//! - `POST /Sessions/Capabilities[/Full]`、`/Sessions/Playing/Ping`：Emby 兼容空应答 stub。
//! - `POST /Sessions/Playing`、`/Progress`、`/Stopped`：播放开始 / 进度 / 终态上报。
//!
//! 全部走认证 + Timeout（authed JSON API zone）；匿名兼容读（无 AuthContext）时 `GET /Sessions` 返回空列表。

use std::sync::Arc;

use axum::Extension;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};

use emrs_core::auth::AuthContext;
use emrs_core::playback::progress::{reached_completion, ticks_to_ms};
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::stores::{image_store, item_store, media_store, user_data_store};
use emrs_service::activity::{Activity, ActivityKey};

use crate::emby::SessionListEntryDto;
use crate::routes::params::resolve_item_id;
use crate::state::AppState;

/// 认证组：Sessions 列表 + 能力/Ping stub + 播放进度上报。
///
/// 每次构建 Router 都创建独立的 [`Activity`]（无全局状态），经 axum
/// `Extension<Arc<Activity>>` 注入本组全部路由；三个 API 前缀共享同一 Router 时共用同一份活动。
pub fn authenticated() -> Router<AppState> {
    authenticated_with_activity(Arc::new(Activity::new()))
}

/// 使用给定活动表构建 Sessions 路由（可注入短 TTL 的 [`Activity`] 以便验证过期淘汰）。
pub fn authenticated_with_activity(activity: Arc<Activity>) -> Router<AppState> {
    Router::new()
        // Sessions 列表（按当前活动 id 精确批取）
        .route("/Sessions", get(sessions))
        // 能力/Ping stub：Emby 客户端上报兼容，空应答 204
        .route("/Sessions/Capabilities/Full", post(no_content))
        .route("/Sessions/Capabilities", post(no_content))
        .route("/Sessions/Playing/Ping", post(no_content))
        // 播放进度上报（真实实现）
        .route("/Sessions/Playing", post(report_playing))
        .route("/Sessions/Playing/Progress", post(report_progress))
        .route("/Sessions/Playing/Stopped", post(report_stopped))
        .layer(Extension(activity))
}

/// 204 空应答。
async fn no_content() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

/// GET /Sessions：当前用户在当前设备上的活跃播放会话（NowPlayingItem + PlaybackPositionTicks）。
/// 用内存 [`Activity`] 的条目 id 集合经 [`item_store::query_items`] 精确批取电影/单集：
/// 只有收到过 `Playing` / `Progress` 且尚未 `Stopped` / 未过期的条目才算会话；
/// 刚开播（0 进度）也显示，不再受历史未看完清单的 `LIMIT 20` 与正进度条件影响。
/// 最多返回 20 条，截断发生在按活动 id 匹配之后。
/// 匿名兼容读（GET/HEAD 无 token）时无 AuthContext，返回空列表。
async fn sessions(
    State(st): State<AppState>,
    Extension(activity): Extension<Arc<Activity>>,
    ctx: Option<axum::Extension<AuthContext>>,
) -> Response {
    let Some(axum::Extension(ctx)) = ctx else {
        return axum::Json(Vec::<SessionListEntryDto>::new()).into_response();
    };
    // 先看内存活动：没有真实活动时直接返回空列表，不查库（历史未完成条目不算会话）。
    let active = activity.active_items(ctx.user_id, &ctx.device.device_id);
    if active.is_empty() {
        return axum::Json(Vec::<SessionListEntryDto>::new()).into_response();
    }
    // 按活动 id 精确批取电影/单集：匹配后再 LIMIT 20，历史再多或进度为 0 都不影响命中。
    let query = ItemQuery {
        user_id: ctx.user_id,
        ids: active.into_iter().collect(),
        item_types: vec![ItemType::Movie, ItemType::Episode],
        limit: 20,
        ..Default::default()
    };
    let items = match item_store::query_items(&st.db, &query).await {
        Ok(result) => result.items,
        Err(e) => {
            tracing::error!(error = %e, "sessions query failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if items.is_empty() {
        return axum::Json(Vec::<SessionListEntryDto>::new()).into_response();
    }
    // 批量预取图片行 id，组装 NowPlayingItem DTO
    let mut ids: Vec<i64> = Vec::with_capacity(items.len() * 2);
    for i in &items {
        ids.push(i.id);
        if let Some(sid) = i.series_id {
            ids.push(sid);
        }
    }
    let flags = image_store::image_ids_batch(&st.db, &ids)
        .await
        .unwrap_or_default();
    let sessions: Vec<SessionListEntryDto> = items
        .iter()
        .map(|item| {
            let now_playing_item = crate::emby::item_to_json(
                &st.cfg.emby.server_id,
                item,
                &crate::emby::ItemImageFlags::from_batch(&flags, item),
                None,
                None,
                None,
            );
            let user_id = ctx.user_id.to_string();
            SessionListEntryDto::new(
                now_playing_item,
                format!("session-{}", item.id),
                &user_id,
                &ctx.username,
                &ctx.device,
                item.play_ms * 10_000,
            )
        })
        .collect();
    axum::Json(sessions).into_response()
}

/// POST /Sessions/Playing：开始播放（`play_count` +1，作为 Resume 标记）。
async fn report_playing(
    State(st): State<AppState>,
    Extension(activity): Extension<Arc<Activity>>,
    Extension(ctx): Extension<AuthContext>,
    body: axum::body::Bytes,
) -> Response {
    let body = parse_json_body(&body);
    let Some(item_id) = item_id_from_body(&body) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(target_id) = resolve_item_id(&st, &item_id).await else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if let Err(e) = user_data_store::mark_started(&st.db, ctx.user_id, target_id).await {
        tracing::error!(error = %e, "mark_started failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // 只有有效且写成功的事件才记为活跃；写失败或无效上报不算播放活动。
    activity.touch(activity_key(&ctx, target_id));
    StatusCode::NO_CONTENT.into_response()
}

/// 构造活动键：按用户 × 设备 × 条目识别，同一用户的不同设备互不覆盖。
fn activity_key(ctx: &AuthContext, item_id: i64) -> ActivityKey {
    ActivityKey::new(ctx.user_id, ctx.device.device_id.clone(), item_id)
}

/// 取上报的 `PositionTicks` 原始整数；缺失或非整数（字符串、小数、空值等）返回 `None`。
/// 负数原样返回，交由 [`ticks_to_ms`] 拒绝，绝不折算成 0。
fn position_ticks_from_body(body: &serde_json::Value) -> Option<i64> {
    body.get("PositionTicks").and_then(|v| v.as_i64())
}

/// 读取 `Failed` 标志：缺失或非布尔按 `false`。
fn is_failed(body: &serde_json::Value) -> bool {
    body.get("Failed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// 宽松解析请求体：Hills 等客户端 POST 时可能不带 `application/json` Content-Type，
/// 用 `Bytes` 提取后自行解析，空体/坏 JSON 一律回退为空对象。
fn parse_json_body(bytes: &axum::body::Bytes) -> serde_json::Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "进度上报 body 解析失败，按空对象处理");
        serde_json::json!({})
    })
}

/// 从进度上报 body 提取 ItemId 字符串。
fn item_id_from_body(body: &serde_json::Value) -> Option<String> {
    body.get("ItemId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// POST /Sessions/Playing/Progress：播放进度。
async fn report_progress(
    State(st): State<AppState>,
    Extension(activity): Extension<Arc<Activity>>,
    Extension(ctx): Extension<AuthContext>,
    body: axum::body::Bytes,
) -> Response {
    let body = parse_json_body(&body);
    let Some(item_id) = item_id_from_body(&body) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(target_id) = resolve_item_id(&st, &item_id).await else {
        return StatusCode::NO_CONTENT.into_response();
    };
    // Failed 或缺失/非法/负 PositionTicks：不覆盖已有进度/已看，也不建立/续期活动，
    // 仍按 Emby 兼容回 204。
    if is_failed(&body) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(play_ms) = position_ticks_from_body(&body).and_then(ticks_to_ms) else {
        return StatusCode::NO_CONTENT.into_response();
    };

    if let Err(e) =
        user_data_store::upsert_progress(&st.db, ctx.user_id, target_id, play_ms, false).await
    {
        tracing::error!(error = %e, "report_progress failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // 只有有效且写成功的事件才记为活跃。
    activity.touch(activity_key(&ctx, target_id));
    StatusCode::NO_CONTENT.into_response()
}

/// POST /Sessions/Playing/Stopped：停止播放（终态进度）。
///
/// 无论位置是否缺失/非法、是否 `Failed`，`Stopped` 都立即结束该条活动会话；
/// 只有 `Failed=false` 且位置为非负整数时才写进度/终态，绝不把缺失位置当成 0 覆盖已有进度。
async fn report_stopped(
    State(st): State<AppState>,
    Extension(activity): Extension<Arc<Activity>>,
    Extension(ctx): Extension<AuthContext>,
    body: axum::body::Bytes,
) -> Response {
    let body = parse_json_body(&body);
    let Some(item_id) = item_id_from_body(&body) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(target_id) = resolve_item_id(&st, &item_id).await else {
        return StatusCode::NO_CONTENT.into_response();
    };
    activity.end(&activity_key(&ctx, target_id));

    // Failed 或缺失/非法/负 PositionTicks：不覆盖已有进度/已看。
    if is_failed(&body) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(position_ticks) = position_ticks_from_body(&body) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(play_ms) = ticks_to_ms(position_ticks) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    // 总时长（Ticks）：顶层 RunTimeTicks，缺失时兼容客户端嵌套的 Item.RunTimeTicks；
    // 都拿不到则回库查 media_source.file_duration（秒 → 100ns ticks）。
    let mut runtime_ticks = body
        .get("RunTimeTicks")
        .and_then(|v| v.as_i64())
        .or_else(|| {
            body.get("Item")
                .and_then(|v| v.get("RunTimeTicks"))
                .and_then(|v| v.as_i64())
        })
        .unwrap_or(0);
    if runtime_ticks <= 0
        && let Ok(Some(media)) = media_store::get_playback_info(&st.db, target_id).await
        && let Some(secs) = media.file_second
    {
        runtime_ticks = secs.saturating_mul(10_000_000);
    }
    // 已看完判定：播放进度 ≥ 总时长的 80%（u128 交叉相乘，防乘法溢出）
    let is_complete = reached_completion(position_ticks, runtime_ticks);

    if let Err(e) =
        user_data_store::upsert_progress(&st.db, ctx.user_id, target_id, play_ms, is_complete).await
    {
        tracing::error!(error = %e, "report_stopped failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

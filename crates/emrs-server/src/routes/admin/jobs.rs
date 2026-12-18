//! 后台 job 端点：扫描 / 刮削 / 流信息回填（探测）/ 目录监听。
//!
//! 元数据分离后的触发语义：
//! - `scan/start` 只**入队** `scan_job(pending)` 并唤醒流水线，实际扫描由
//!   Pipeline 的 scan 循环消费（单一消费者）；job 包装层轮询 DB 行进度。
//! - `scrape/start` 重置范围内条目为 `pending` 并唤醒 Scrape 阶段；
//!   未配置 TMDB key 时按旧契约把候选计为 skipped 后立即完成。

use std::path::PathBuf;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use emrs_infra::db::Db;
use emrs_infra::probe::DEFAULT_PROBE_TIMEOUT;
use emrs_infra::scanner::{ProbeOutcome, Scanner};
use emrs_infra::stores::library_store::{self, ScanLibraryRow};
use emrs_infra::stores::media_store;
use emrs_infra::stores::scan_job_store::{self, ScanBatchState, ScanBatchStatus};
use emrs_service::importer::pipeline::PIPELINE_DISABLED_ERROR;

use crate::state::AppState;

#[derive(Deserialize, Default)]
pub(super) struct ScanInput {
    /// 指定路径扫描；缺省扫描全部库根。
    path: Option<String>,
}

/// 查询所有库根（从 library_path 表，按 path 去重）。
async fn library_roots(st: &AppState) -> Vec<PathBuf> {
    let rows = sqlx::query_scalar::<_, String>("SELECT DISTINCT lp.path FROM library_path lp")
        .fetch_all(st.db.pool())
        .await
        .unwrap_or_default();
    rows.into_iter().map(PathBuf::from).collect()
}

/// POST /admin/library/scan/start：单事务按库创建共享 batch_id 的 pending 任务。
///
/// 一库多挂载点只写一行（消费时扫描该库全部路径）；`job_id` 即批次 UUID，可在
/// 重启后继续 GET/DELETE。创建失败整体回滚，不再轮询内存 JobManager。
pub(super) async fn start_scan(
    State(st): State<AppState>,
    body: Option<axum::extract::Json<ScanInput>>,
) -> Response {
    let path = body.and_then(|axum::extract::Json(b)| b.path);

    // 扫描只作用于已登记媒体库，绝不在扫描时新建库；未指定路径时取全部有挂载点的库。
    let libs: Vec<ScanLibraryRow> = match path.as_deref().map(str::trim) {
        Some(p) if !p.is_empty() => {
            match library_store::find_scan_library_by_path(&st.db, p).await {
                Ok(Some(row)) => vec![row],
                Ok(None) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "该路径未登记为媒体库，请先在「媒体库」页新建",
                    )
                        .into_response();
                }
                Err(e) => {
                    tracing::error!(error = %e, "start_scan: resolve library failed");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "扫描入队失败").into_response();
                }
            }
        }
        _ => match library_store::list_scan_libraries(&st.db).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "start_scan: list libraries failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "扫描入队失败").into_response();
            }
        },
    };
    if libs.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "无可扫描的媒体库（先在「媒体库」页新建）",
        )
            .into_response();
    }

    let library_ids: Vec<i64> = libs.iter().map(|lib| lib.id).collect();
    let created = match scan_job_store::create_batch(&st.db, &library_ids, "admin").await {
        Ok(created) => created,
        Err(e) => {
            tracing::error!(error = %e, "扫描入队失败");
            return (StatusCode::INTERNAL_SERVER_ERROR, "扫描入队失败").into_response();
        }
    };
    if st.pipeline.is_enabled() {
        st.pipeline.notify_scan();
    } else {
        // 禁用流水线时没有消费者：直接结算为 failed，不能让批次永远 pending。
        if let Err(e) =
            scan_job_store::fail_batch(&st.db, &created.batch_id, PIPELINE_DISABLED_ERROR).await
        {
            tracing::error!(
                batch_id = %created.batch_id,
                error = %e,
                "禁用流水线时结算扫描批次失败"
            );
            // 结算失败时唤醒禁用收口循环重试，避免批次滞留 pending。
            st.pipeline.notify_scan();
        }
    }

    axum::Json(json!({ "job_id": created.batch_id, "kind": "scan" })).into_response()
}

/// 把数据库批次聚合映射为与旧内存 `JobView` 字段兼容的扫描任务 JSON。
fn scan_job_view_json(id: &str, batch: &ScanBatchStatus) -> serde_json::Value {
    let progress = match batch.state {
        ScanBatchState::Running => {
            format!("扫描中 running={} pending={}", batch.running, batch.pending)
        }
        _ => String::new(),
    };
    let mut body = json!({
        "id": id,
        "kind": "scan",
        "status": batch.state.as_str(),
        "progress": progress,
        "summary": {
            "roots": &batch.roots,
            "media": batch.media,
            "errors": batch.errors,
            "jobs": batch.jobs.len(),
            "canceled": batch.canceled,
        },
        "error": &batch.error,
        "created_at": &batch.created_at,
        "finished_at": &batch.finished_at,
    });
    if batch.state == ScanBatchState::Running {
        body["cancel_hint"] = json!("DELETE /admin/library/scan/{id} 可取消");
    }
    body
}

/// GET /admin/library/scan/{id}：直接按批次 UUID 聚合数据库中的扫描任务状态。
pub(super) async fn get_scan_job(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    let Ok(uid) = uuid::Uuid::parse_str(&id) else {
        return (StatusCode::BAD_REQUEST, "job id 格式错误").into_response();
    };
    let batch_id = uid.to_string();
    match scan_job_store::batch_status(&st.db, &batch_id).await {
        Ok(Some(batch)) => axum::Json(scan_job_view_json(&batch_id, &batch)).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(batch_id, error = %e, "get_scan_job failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// DELETE /admin/library/scan/{id}：协作取消批次中未终态的任务。
///
/// 仅当存在 pending/running 行并成功置 canceled 时返回 204；已完成/已取消/未知批次 404。
pub(super) async fn cancel_scan_job(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Ok(uid) = uuid::Uuid::parse_str(&id) else {
        return (StatusCode::BAD_REQUEST, "job id 格式错误").into_response();
    };
    match scan_job_store::cancel_batch(&st.db, &uid.to_string()).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(batch_id = %uid, error = %e, "cancel_scan_job failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(Deserialize, Default)]
pub(super) struct ScrapeInput {
    /// 指定库 ID；缺省刮削全部库。
    library_id: Option<i64>,
    /// 强制重新刮削（忽略已有 tmdb_id，全部重置为 pending）。
    #[serde(default)]
    force: bool,
}

/// 范围内条目状态分布（movie/series）。
async fn scrape_distribution(
    db: &Db,
    library_id: Option<i64>,
    only_missing_tmdb: bool,
) -> Vec<(String, i64)> {
    let mut sql = String::from(
        "SELECT scrape_status, COUNT(*) FROM item \
         WHERE type IN ('movie', 'series')",
    );
    if only_missing_tmdb {
        sql.push_str(" AND (tmdb_id IS NULL OR tmdb_id = '')");
    }
    if library_id.is_some() {
        sql.push_str(" AND library_id = ?");
    }
    sql.push_str(" GROUP BY scrape_status");
    let mut q = sqlx::query_as::<_, (String, i64)>(&sql);
    if let Some(lid) = library_id {
        q = q.bind(lid);
    }
    q.fetch_all(db.pool()).await.unwrap_or_default()
}

/// POST /admin/library/scrape/start：元数据刮削。force 时重置范围条目为 pending
/// 并等待 Scrape 阶段清空 backlog；未配置 TMDB key 时候选计 skipped 立即完成（旧契约）。
pub(super) async fn start_scrape(
    State(st): State<AppState>,
    body: Option<axum::extract::Json<ScrapeInput>>,
) -> Response {
    let (library_id, force) = match body {
        Some(axum::extract::Json(b)) => (b.library_id.filter(|&v| v > 0), b.force),
        None => (None, false),
    };
    let tmdb_configured = !st.cfg.tmdb.api_key.is_empty();
    let db = st.db.clone();
    let jobs = st.jobs.clone();

    // force：无论是否配置 key 都执行状态重置（未配置时条目滞留 pending，
    // 配置后由流水线自然消化——与旧行为一致）
    let mut reset_count = 0i64;
    if force {
        let mut q = sqlx::query(
            "UPDATE item SET scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
             WHERE type IN ('movie', 'series')",
        )
        .bind(crate::emby::format_time_now());
        if let Some(lid) = library_id {
            q = sqlx::query(
                "UPDATE item SET scrape_status = 'pending', scrape_attempts = 0, updated_at = ? \
                 WHERE type IN ('movie', 'series') AND library_id = ?",
            )
            .bind(crate::emby::format_time_now())
            .bind(lid);
        }
        match q.execute(db.pool()).await {
            Ok(r) => reset_count = r.rows_affected() as i64,
            Err(e) => {
                tracing::error!(error = %e, "scrape force 重置失败");
                return (StatusCode::INTERNAL_SERVER_ERROR, "重置失败").into_response();
            }
        }
        st.pipeline.notify_scrape();
    }

    let job_id = st.jobs.spawn("scrape", move |job_id| async move {
        // 未配置 key：沿用旧契约，候选计 skipped 后立即完成
        if !tmdb_configured {
            let rows = scrape_distribution(&db, library_id, !force).await;
            let skipped: i64 = rows.iter().map(|(_, c)| *c).sum();
            return Ok(json!({
                "library_id": library_id,
                "force": force,
                "reset": reset_count,
                "scraped": 0,
                "skipped": skipped,
                "none": 0,
                "failed": 0,
                "tmdb_configured": false,
            }));
        }

        // 已配置：非 force 仅上报分布快照（后台自动消化）；force 等 backlog 清空
        let snapshot = |rows: Vec<(String, i64)>| {
            let pick = |name: &str| {
                rows.iter()
                    .find(|(s, _)| s == name)
                    .map(|(_, c)| *c)
                    .unwrap_or(0)
            };
            json!({
                "pending": pick("pending"),
                "scraped": pick("scraped"),
                "none": pick("none"),
                "failed": pick("failed"),
            })
        };

        let base = json!({
            "library_id": library_id,
            "force": force,
            "reset": reset_count,
            "tmdb_configured": true,
        });

        if !force {
            let rows = scrape_distribution(&db, library_id, false).await;
            let pending_now = rows
                .iter()
                .find(|(s, _)| s == "pending")
                .map(|(_, c)| *c)
                .unwrap_or(0);
            jobs.set_progress(&job_id, format!("当前 pending {pending_now}"));
            return Ok(merge_json(base, snapshot(rows)));
        }

        loop {
            let rows = scrape_distribution(&db, library_id, false).await;
            let remaining = rows
                .iter()
                .filter(|(s, _)| s == "pending" || s == "scraping")
                .map(|(_, c)| *c)
                .sum::<i64>();
            if remaining == 0 {
                let final_dist = snapshot(rows);
                return Ok(merge_json(base, final_dist));
            }
            if jobs.is_cancelled(&job_id) {
                return Ok(merge_json(base, json!({ "canceled": true })));
            }
            jobs.set_progress(&job_id, format!("刮削中 剩余 {remaining}"));
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    });

    axum::Json(json!({ "job_id": job_id.to_string(), "kind": "scrape", "force": force }))
        .into_response()
}

/// 浅合并两个 JSON 对象（a 为底，b 覆盖同名键）。
fn merge_json(a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    let mut out = a;
    if let (Some(map_a), Some(map_b)) = (out.as_object_mut(), b.as_object()) {
        for (k, v) in map_b {
            map_a.insert(k.clone(), v.clone());
        }
    }
    out
}

/// GET /admin/library/scrape/{id}：刮削 job 状态轮询。
pub(super) async fn get_scrape_job(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    match uuid::Uuid::parse_str(&id) {
        Ok(uid) => match st.jobs.get(&uid) {
            Some(view) => axum::Json(view.to_json()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(_) => (StatusCode::BAD_REQUEST, "job id 格式错误").into_response(),
    }
}

/// probe/start 查询参数。
#[derive(Debug, Default, Deserialize)]
pub(super) struct ProbeOpts {
    /// 强制纳入全部本地视频；仍只补缺失字段，不覆盖已有可用探测结果。
    force: Option<String>,
}

impl ProbeOpts {
    fn force(&self) -> bool {
        self.force
            .as_deref()
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
    }
}

/// POST /admin/library/probe/start：对本地视频执行统一探测并回填流信息。
/// 默认仅处理缺失 metadata/时长的视频；`?force=1` 纳入全部本地视频，但失败、空结果
/// 或过期快照都不会覆盖已有可用结果。自动探测仍由 Probe 阶段消费 pending 源。
pub(super) async fn start_probe(
    State(st): State<AppState>,
    Query(opts): Query<ProbeOpts>,
) -> Response {
    let force = opts.force();
    let source_ids = match media_store::list_probe_source_ids(&st.db, force).await {
        Ok(ids) => ids,
        Err(error) => {
            tracing::error!(error = %error, "probe: 查询待探测媒体失败");
            return (StatusCode::INTERNAL_SERVER_ERROR, "查询待探测媒体失败").into_response();
        }
    };
    let pending = source_ids.len();
    if pending == 0 {
        return axum::Json(json!({
            "job_id": null,
            "kind": "probe",
            "force": force,
            "pending": 0,
            "message": "没有需要回填流信息的本地视频",
        }))
        .into_response();
    }

    let db = st.db.clone();
    let jobs = st.jobs.clone();
    let job_id = st.jobs.spawn("probe", move |job_id| async move {
        let scanner = Scanner::new(db, String::new());
        let mut updated = 0usize;
        let mut missing = 0usize;
        let mut failed = 0usize;
        for (i, source_id) in source_ids.iter().enumerate() {
            if jobs.is_cancelled(&job_id) {
                break;
            }
            jobs.set_progress(&job_id, format!("探测 {i}/{}", source_ids.len()));
            let result = if force {
                scanner
                    .probe_media_source_force(*source_id, DEFAULT_PROBE_TIMEOUT)
                    .await
            } else {
                scanner
                    .probe_media_source_with_timeout(*source_id, DEFAULT_PROBE_TIMEOUT)
                    .await
            };
            match result {
                Ok(ProbeOutcome::Updated) => updated += 1,
                Ok(ProbeOutcome::Missing) => missing += 1,
                Ok(ProbeOutcome::Failed) => {
                    failed += 1;
                    tracing::warn!(media_source_id = *source_id, "probe: ffprobe 探测失败");
                }
                Ok(ProbeOutcome::Unchanged | ProbeOutcome::Superseded) => {}
                Err(error) => {
                    tracing::error!(media_source_id = *source_id, error = %error, "probe: 结果落库失败");
                    return Err(error);
                }
            }
        }
        Ok(json!({
            "kind": "probe",
            "force": force,
            "pending": pending,
            "updated": updated,
            "missing": missing,
            "failed": failed,
        }))
    });

    axum::Json(json!({ "job_id": job_id.to_string(), "kind": "probe", "force": force, "pending": pending }))
        .into_response()
}

/// GET /admin/library/probe/{id}：流信息回填 job 状态轮询。
pub(super) async fn get_probe_job(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    match uuid::Uuid::parse_str(&id) {
        Ok(uid) => match st.jobs.get(&uid) {
            Some(view) => axum::Json(view.to_json()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(_) => (StatusCode::BAD_REQUEST, "job id 格式错误").into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct WatchInput {
    /// 监听根；缺省监听全部库根。
    roots: Option<Vec<String>>,
}

/// POST /admin/library/watch/start：开始目录监听。
pub(super) async fn start_watch(
    State(st): State<AppState>,
    body: Option<axum::extract::Json<WatchInput>>,
) -> Response {
    let roots: Vec<PathBuf> = match body.and_then(|axum::extract::Json(b)| b.roots) {
        Some(list) if !list.is_empty() => list.into_iter().map(PathBuf::from).collect(),
        _ => library_roots(&st).await,
    };
    if roots.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "无可监听的库根（先创建库或传 roots）",
        )
            .into_response();
    }

    match st.watcher.start(roots).await {
        Ok((ok, failed)) => axum::Json(json!({ "watching": ok, "failed": failed })).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "start_watch failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "启动监听失败").into_response()
        }
    }
}

/// GET /admin/library/watch：监听状态。
pub(super) async fn watch_status(State(st): State<AppState>) -> Response {
    axum::Json(st.watcher.status().await).into_response()
}

/// DELETE /admin/library/watch：停止监听。
pub(super) async fn stop_watch(State(st): State<AppState>) -> Response {
    st.watcher.stop().await;
    StatusCode::NO_CONTENT.into_response()
}

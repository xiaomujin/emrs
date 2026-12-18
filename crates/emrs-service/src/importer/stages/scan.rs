//! Stage 1: Scan — 遍历 library_path，创建/更新 item + media_source 记录。
//! 从 scanner.rs 拆出，保留 Scanner 公开入口的兼容语义。
//!
//! 入队约定：admin / watcher 一律经 `scan_job_store` 写入 `scan_job(pending)`
//! 并由 Pipeline 的 scan 循环消费——单一扫描消费者，天然串行，避免并发
//! SELECT-then-INSERT upsert 竞态。任务的领取与结算以数据库为准：按
//! `WHERE status='pending'` 原子领取，所有挂载点处理完只写一次终态。

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::scanner::{ScanStats, Scanner};
use emrs_infra::stores::library_store;
use emrs_infra::stores::scan_job_store::{self, ClaimedScanJob, ScanJobCounts};

use crate::importer::pipeline::ScanJobOutcome;

/// 折算单次挂载点扫描的计数：added = 电影 + 剧集 + 单集，updated = 媒体源数，
/// scanned_dirs = 本挂载点已完成处理（`ScanStats.libraries` 即一次成功返回的挂载点）。
fn counts_of(stats: &ScanStats) -> ScanJobCounts {
    ScanJobCounts {
        scanned_dirs: stats.libraries as i64,
        added: (stats.movies + stats.series + stats.episodes) as i64,
        updated: stats.media as i64,
    }
}

/// 扫描阶段：递归扫描目录，创建 item/media_source 记录。
///
/// 本阶段委托 Scanner::scan_path 完成实际扫描工作，
/// 并管理 scan_job 全生命周期（pending/running/done/failed/canceled）。
pub struct ScanStage {
    db: Arc<Db>,
    scanner: Scanner,
}

impl ScanStage {
    /// 用默认（无 TMDB）扫描器构造阶段。
    pub fn new(db: Arc<Db>) -> Self {
        let scanner = Scanner::new(db.clone(), String::new());
        Self { db, scanner }
    }

    /// 构造带 TMDB 与出网客户端的扫描阶段（默认无写节流）。
    pub fn with_tmdb(db: Arc<Db>, tmdb_api_key: String, outbound: Arc<Outbound>) -> Self {
        Self::with_tmdb_and_yield(db, tmdb_api_key, outbound, 0, 0)
    }

    /// 带扫描写库节流参数的构造（`yield_every_files`/`yield_ms` 见 [`Scanner::with_yield`]）。
    pub fn with_tmdb_and_yield(
        db: Arc<Db>,
        tmdb_api_key: String,
        outbound: Arc<Outbound>,
        yield_every_files: usize,
        yield_ms: u64,
    ) -> Self {
        let scanner = Scanner::with_outbound(db.clone(), tmdb_api_key, outbound)
            .with_yield(yield_every_files, yield_ms);
        Self { db, scanner }
    }

    /// 扫描指定路径，创建/更新库记录并扫描媒体文件。
    pub async fn scan_path(&self, path: &Path) -> Result<ScanStats> {
        self.scanner.scan_path(path).await
    }

    /// 创建 scan_job 记录（委托 [`scan_job_store::create`]，单条任务自带批次 UUID）。
    pub async fn create_scan_job(&self, library_id: i64, triggered_by: &str) -> Result<i64> {
        scan_job_store::create(&self.db, library_id, triggered_by).await
    }

    /// 判断任务是否已不再归本消费者所有（被取消、被删除或已被其它路径结算）。
    async fn is_canceled(&self, job_id: i64) -> Result<bool> {
        let status = scan_job_store::status_of(&self.db, job_id).await?;
        Ok(status.as_deref() != Some(scan_job_store::STATUS_RUNNING))
    }

    /// 条件写入终态并映射结果：写入 done 才 Clean；写入 failed 为 Failed；
    /// 条件未命中（期间被取消）为 Canceled。数据库错误原样向上返回。
    async fn settle(
        &self,
        job_id: i64,
        status: &str,
        counts: ScanJobCounts,
        error: Option<String>,
    ) -> Result<ScanJobOutcome> {
        let written =
            scan_job_store::finish(&self.db, job_id, status, counts, error.as_deref()).await?;
        if !written {
            return Ok(ScanJobOutcome::Canceled);
        }
        Ok(if status == scan_job_store::STATUS_DONE {
            ScanJobOutcome::Clean
        } else {
            ScanJobOutcome::Failed
        })
    }

    /// 执行一条已领取的扫描任务：逐个扫描本库全部挂载点，累计计数与错误，
    /// 最后只写一次终态、计数和错误详情。
    ///
    /// - 每个挂载点开始前检查数据库状态，被取消则立即停止且不改写取消终态；
    /// - 空路径、挂载点 IO/解析失败、`stats.errors > 0`、数据库错误都落 failed，
    ///   不会向调用方报告干净完成；
    /// - 取消或失败的任务返回对应分类，流水线据此隔离本轮的删除清理；
    /// - 终态写入本身失败时返回 Err（行保持 running，待下次启动恢复）。
    pub async fn run_claimed_job(&self, job: &ClaimedScanJob) -> Result<ScanJobOutcome> {
        if self.is_canceled(job.id).await? {
            return Ok(ScanJobOutcome::Canceled);
        }
        let paths = match library_store::paths_of_library(&self.db, job.library_id).await {
            Ok(paths) => paths,
            Err(e) => {
                let detail = format!("读取媒体库 {} 挂载点失败: {e:#}", job.library_id);
                return self
                    .settle(
                        job.id,
                        scan_job_store::STATUS_FAILED,
                        ScanJobCounts::default(),
                        Some(detail),
                    )
                    .await;
            }
        };
        if paths.is_empty() {
            let detail = format!("媒体库 {} 没有可用扫描路径", job.library_id);
            return self
                .settle(
                    job.id,
                    scan_job_store::STATUS_FAILED,
                    ScanJobCounts::default(),
                    Some(detail),
                )
                .await;
        }

        let mut scanned_dirs = 0i64;
        let mut added = 0i64;
        let mut updated = 0i64;
        let mut errors: Vec<String> = Vec::new();
        for path in &paths {
            if self.is_canceled(job.id).await? {
                return Ok(ScanJobOutcome::Canceled);
            }
            match self.scan_path(Path::new(path)).await {
                Ok(stats) => {
                    let counts = counts_of(&stats);
                    scanned_dirs += counts.scanned_dirs;
                    added += counts.added;
                    updated += counts.updated;
                    if stats.errors > 0 {
                        errors.push(format!("{path}: 扫描报告 {} 个错误", stats.errors));
                    }
                }
                Err(e) => errors.push(format!("{path}: {e:#}")),
            }
        }
        if self.is_canceled(job.id).await? {
            return Ok(ScanJobOutcome::Canceled);
        }
        let counts = ScanJobCounts {
            scanned_dirs,
            added,
            updated,
        };
        if errors.is_empty() {
            self.settle(job.id, scan_job_store::STATUS_DONE, counts, None)
                .await
        } else {
            self.settle(
                job.id,
                scan_job_store::STATUS_FAILED,
                counts,
                Some(errors.join("; ")),
            )
            .await
        }
    }

    /// 统一扫描入口：定位/创建库记录后写入 `scan_job(pending)` 行，
    /// 由 Pipeline 的 scan 循环消费。admin 路由与目录监听共用。
    /// 返回 scan_job id（调用方随后调 `Pipeline::notify_scan()` 加速唤醒）。
    pub async fn enqueue_library_scan(&self, root: &Path, triggered_by: &str) -> Result<i64> {
        let library_id = library_store::library_id_for_path(&self.db, root).await?;
        self.create_scan_job(library_id, triggered_by).await
    }
}

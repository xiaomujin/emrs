//! 流水线协调器：启动独立 tokio 任务循环，轮询各阶段待处理项。
//!
//! 阶段顺序：Scan → Probe → Scrape（Identify 已并入 Scrape 单一消费者）
//! 每阶段独立轮询，状态全部落 DB（`item.scrape_status` / `media_source.status` /
//! `scan_job`），重启不丢任务，内存仅管轮询节奏。
//!
//! 语义（元数据分离）：
//! - Scan 消费 `scan_job(pending)`：只落物理事实（目录遍历、item 树、media_source 入 pending）
//! - Probe 消费 `media_source(status='pending', protocol='file')`：ffprobe 回填 → ok/failed
//! - Scrape 消费 `item(scrape_status='pending')`：TMDB 匹配/按 ID 快路径 → scraped/none/retry
//!
//! 图片不落盘：DB 只存上游 URL，`/Items/{id}/Images/*` 路由按 `?tag=img-{行 id}`
//! 查回该 URL，再重定向（默认）或经 HttpClient 代理返回。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::Notify;
use tracing::{info, warn};

use emrs_core::config::PipelineConfig;
use emrs_core::scan::ScanWaker;
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::stores::{item_store, library_store};

use super::cleanup::{self, CleanupTracker};
use super::stages::{ProbeStage, ScanStage, ScrapeStage};

/// 流水线协调器。
///
/// `start()` 生成 3 个独立 tokio 任务，各自按配置间隔轮询 DB。
/// `notify()` 可立即唤醒某阶段（如 watch 触发后唤醒 scan、手动识别后唤醒 scrape）。
pub struct Pipeline {
    db: Arc<Db>,
    config: PipelineConfig,
    tmdb_api_key: String,
    outbound: Arc<Outbound>,
    /// scan 阶段唤醒信号
    scan_notify: Arc<Notify>,
    /// probe 阶段唤醒信号
    probe_notify: Arc<Notify>,
    /// scrape 阶段唤醒信号
    scrape_notify: Arc<Notify>,
    /// 媒体源缺失的仅内存跟踪（进程重启重新计时）。
    cleanup: CleanupTracker,
}

impl Pipeline {
    pub fn new(
        db: Arc<Db>,
        config: PipelineConfig,
        tmdb_api_key: String,
        outbound: Arc<Outbound>,
    ) -> Self {
        Self {
            db,
            config,
            tmdb_api_key,
            outbound,
            scan_notify: Arc::new(Notify::new()),
            probe_notify: Arc::new(Notify::new()),
            scrape_notify: Arc::new(Notify::new()),
            cleanup: CleanupTracker::default(),
        }
    }

    /// 启动后台轮询。返回后各阶段在独立 tokio 任务中运行。
    pub fn start(self: &Arc<Self>) {
        if !self.config.enabled {
            info!("媒体流水线已禁用（pipeline.enabled=false）");
            return;
        }

        // 崩溃恢复：上次进程退出时滞留在 scraping 的条目复位为 pending（委托 item_store）
        let db = self.db.clone();
        tokio::spawn(async move {
            match item_store::reset_stale_scraping(&db).await {
                Ok(count) if count > 0 => {
                    info!(count, "启动清扫：scraping 条目复位为 pending");
                }
                Ok(_) => {}
                Err(e) => warn!(error = %e, "启动清扫失败"),
            }
        });

        let this = self.clone();
        tokio::spawn(async move {
            this.run_scan_loop().await;
        });

        let this = self.clone();
        tokio::spawn(async move {
            this.run_probe_loop().await;
        });

        let this = self.clone();
        tokio::spawn(async move {
            this.run_scrape_loop().await;
        });

        info!(
            poll_secs = self.config.poll_interval_secs,
            probe_conc = self.config.probe_concurrency,
            scrape_rate_per_sec = self.config.scrape_rate_limit_per_sec,
            retry_max = self.config.scrape_retry_max_attempts,
            delete_check_secs = self.config.delete_check_interval_secs,
            delete_grace_secs = self.config.delete_grace_secs,
            "三阶段流水线已启动（Scan / Probe / Scrape）"
        );
    }

    /// 唤醒 scan 阶段（如 watch 触发后）。
    pub fn notify_scan(&self) {
        self.scan_notify.notify_one();
    }

    /// 唤醒 probe 阶段。
    pub fn notify_probe(&self) {
        self.probe_notify.notify_one();
    }

    /// 唤醒 scrape 阶段（如手动识别 / force 重置后）。
    pub fn notify_scrape(&self) {
        self.scrape_notify.notify_one();
    }

    /// Scan 阶段：处理 pending scan_job，逐个执行目录扫描。
    ///
    /// 定时兜底从本循环启动时刻独立起算，只在到期时推进，不因成功扫描重置。
    /// 每轮收集成功库与失败库（路径异常、空路径、`stats.errors > 0`）：失败库本轮
    /// 不清理并清除缺失记录；到期时把全部库合并进成功库（排除失败库），每库最多检查一次。
    async fn run_scan_loop(&self) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let delete_interval = Duration::from_secs(self.config.delete_check_interval_secs.max(60));
        let mut next_delete_check = Instant::now() + delete_interval;

        loop {
            tokio::select! {
                _ = self.scan_notify.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }

            let stage = ScanStage::with_tmdb_and_yield(
                self.db.clone(),
                self.tmdb_api_key.clone(),
                self.outbound.clone(),
                self.config.scan_yield_every_files,
                self.config.scan_yield_ms,
            );

            let pending = stage.pending_scan_jobs().await;
            let mut clean_libraries = HashSet::new();
            let mut failed_libraries = HashSet::new();
            for job in pending {
                stage.update_scan_job_status(job.id, "running", None).await;
                let paths = match library_store::paths_of_library(&self.db, job.library_id).await {
                    Ok(paths) => paths,
                    Err(e) => {
                        warn!(
                            job_id = job.id,
                            library_id = job.library_id,
                            error = %e,
                            "读取媒体库路径失败"
                        );
                        failed_libraries.insert(job.library_id);
                        stage.update_scan_job_status(job.id, "failed", None).await;
                        continue;
                    }
                };
                if paths.is_empty() {
                    warn!(
                        job_id = job.id,
                        library_id = job.library_id,
                        "媒体库没有可用扫描路径"
                    );
                    failed_libraries.insert(job.library_id);
                    stage.update_scan_job_status(job.id, "failed", None).await;
                    continue;
                }

                let mut had_error = false;
                let mut clean = true;
                for path in &paths {
                    match stage.scan_path(&PathBuf::from(&path)).await {
                        Ok(stats) => {
                            stage
                                .update_scan_job_status(job.id, "done", Some(&stats))
                                .await;
                            if stats.errors > 0 {
                                clean = false;
                                failed_libraries.insert(job.library_id);
                            }
                        }
                        Err(e) => {
                            warn!(job_id = job.id, path, error = %e, "scan 失败");
                            had_error = true;
                            clean = false;
                            failed_libraries.insert(job.library_id);
                        }
                    }
                }
                if had_error {
                    stage.update_scan_job_status(job.id, "failed", None).await;
                }
                if clean {
                    clean_libraries.insert(job.library_id);
                }
            }
            // 同轮只要有任务失败，该库就不能被其它同库任务或定时兜底清理，并重新计时。
            for library_id in &failed_libraries {
                clean_libraries.remove(library_id);
                self.cleanup.forget_library(*library_id);
            }

            let now = Instant::now();
            if now >= next_delete_check {
                // 只在到期时推进时钟；合并全部库（排除本轮失败库），成功库已去重。
                next_delete_check = now + delete_interval;
                match library_store::list_libraries(&self.db).await {
                    Ok(libraries) => {
                        for library in libraries {
                            if !failed_libraries.contains(&library.id) {
                                clean_libraries.insert(library.id);
                            }
                        }
                    }
                    Err(e) => warn!(error = %e, "兜底删除检测读取媒体库失败"),
                }
            }

            for library_id in clean_libraries {
                match self.detect_deletions_for_library(library_id).await {
                    Ok(count) if count > 0 => {
                        info!(library_id, count, "删除检测清理完成");
                    }
                    Ok(_) => {}
                    Err(e) => warn!(library_id, error = %e, "删除检测失败"),
                }
            }
        }
    }

    /// Probe 阶段：轮询 media_source.status='pending'（file 协议），并发 ffprobe 回填
    /// metadata/chapters 后置 ok；探测失败置 failed（播放链路不读 status）。
    async fn run_probe_loop(&self) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let batch = (self.config.probe_concurrency as i64 * 4).max(8);
        loop {
            tokio::select! {
                _ = self.probe_notify.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }

            let stage = ProbeStage::with_concurrency_and_yield(
                self.db.clone(),
                self.config.probe_concurrency,
                self.config.probe_yield_ms,
            );
            let (total, ok, failed) = stage.run_pending(batch).await;
            if total > 0 {
                // 收尾 checkpoint：把本轮探测写入的 WAL 刷回主库并截断，
                // 避免长扫描 + 探测期间 WAL 文件无界增长。
                let _ = self.db.checkpoint_truncate().await;
                info!(total, ok, failed, "probe 阶段处理完成");
            }
        }
    }

    /// Scrape 阶段：单一消费者轮询 item.scrape_status='pending'（series 优先），
    /// TMDB 搜索或按 ID 快路径 → scraped/none/retry（见 stages/scrape.rs 状态机注释）。
    async fn run_scrape_loop(&self) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let batch = self.config.scrape_concurrency as i64;
        loop {
            tokio::select! {
                _ = self.scrape_notify.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }

            if self.tmdb_api_key.is_empty() {
                continue;
            }

            let stage = ScrapeStage::with_options(
                self.db.clone(),
                self.tmdb_api_key.clone(),
                self.outbound.clone(),
                self.config.scrape_retry_max_attempts,
                self.config.scrape_rate_limit_per_sec,
            );
            let stats = stage.run_pending(batch).await;
            if stats.scraped > 0 || stats.failed > 0 || stats.none > 0 {
                info!(
                    scraped = stats.scraped,
                    none = stats.none,
                    retried_or_failed = stats.failed,
                    skipped = stats.skipped,
                    "scrape 阶段处理完成"
                );
            }
        }
    }

    /// 删除检测：显式检查全部媒体库的已知协议媒体源，返回实际删除的源数量。
    ///
    /// 每库按 [`Self::detect_deletions_for_library`] 的规则独立判断；清扫任一步
    /// 数据库出错都会向上返回。扫描完成后的自动检查只对成功且无错误的库单独调用。
    pub async fn detect_deletions(&self) -> Result<usize> {
        let libraries = library_store::list_libraries(&self.db).await?;
        let mut removed = 0;
        for library in libraries {
            removed += self.sweep_library(library.id).await?;
        }
        if removed > 0 {
            let _ = self.db.checkpoint_truncate().await;
        }
        Ok(removed)
    }

    /// 只检查并清理指定媒体库的已知协议媒体源，返回实际删除的源数量。
    ///
    /// 按库分页读取源：有 `origin_path` 的新源只核对来源文件，旧库普通本地文件回退
    /// `path`，旧 `.strm` 保留；按路径组件匹配最长的注册挂载根。只把 `NotFound` 纳入
    /// 候选，同一源至少两次独立检查确认缺失且超过 `delete_grace_secs` 宽限期后，才在
    /// 删除前再次核实并调用事务条件删除。根不可读、挂载点全量消失、库外/含 `..` 等
    /// 一律保留。调用方须在库扫描成功且 `stats.errors == 0` 后调用。
    pub async fn detect_deletions_for_library(&self, library_id: i64) -> Result<usize> {
        let removed = self.sweep_library(library_id).await?;
        if removed > 0 {
            let _ = self.db.checkpoint_truncate().await;
        }
        Ok(removed)
    }

    /// 单库清理入口（不做 WAL checkpoint，由公开入口汇总后统一刷盘）。
    async fn sweep_library(&self, library_id: i64) -> Result<usize> {
        let result = cleanup::sweep_library(
            &self.db,
            library_id,
            Duration::from_secs(self.config.delete_grace_secs),
            &self.cleanup,
        )
        .await;
        if result.is_err() {
            // 清理检查未能完整完成：不能沿用这之前的缺失计时。
            self.cleanup.forget_library(library_id);
        }
        result
    }
}

/// watcher（emrs-infra）入队 scan_job 后立即唤醒 scan 循环：
/// 复用 [`Pipeline::notify_scan`] 的固有实现（裁定 B1-2 依赖注入）。
impl ScanWaker for Pipeline {
    fn wake_scan(&self) {
        Pipeline::notify_scan(self);
    }
}

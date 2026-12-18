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
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{info, warn};

use emrs_core::config::PipelineConfig;
use emrs_core::scan::ScanWaker;
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::stores::{item_store, library_store, scan_job_store};

use super::cleanup::{self, CleanupTracker};
use super::stages::{ProbeStage, ScanStage, ScrapeStage};

/// 一条已领取扫描任务的结算分类，供流水线隔离本轮删除清理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanJobOutcome {
    /// 全部挂载点成功且无错误，可参与本库清理。
    Clean,
    /// 路径、错误统计或数据库失败，本轮不得清理本库。
    Failed,
    /// 被用户取消，本轮不得清理本库。
    Canceled,
}

/// 流水线禁用时写入未执行扫描任务的错误说明（管理端也复用）。
pub const PIPELINE_DISABLED_ERROR: &str =
    "媒体流水线已禁用（pipeline.enabled=false），扫描任务未执行";

/// [`Pipeline::shutdown`] 默认等待后台任务主动退出的上限；超时后强制中止并回收。
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// 流水线生命周期：只启动一次，并保留关闭发送端与启动编排任务句柄。
#[derive(Default)]
struct PipelineLifecycle {
    /// 是否已接受过 `start()`（重复调用直接忽略）。
    started: bool,
    /// 关闭信号发送端：false 运行、true 关闭。
    shutdown_tx: Option<watch::Sender<bool>>,
    /// 编排任务（可取消的启动恢复 → 登记阶段循环）。
    orchestrator: Option<JoinHandle<()>>,
}

/// 一轮扫描队列消费的库分类：干净库可清理，失败/取消库本轮必须隔离。
#[derive(Debug, Default)]
struct ScanQueueRound {
    /// 本轮实际领取的任务数。
    processed: usize,
    /// 干净完成、可参与删除清理的库。
    clean_libraries: HashSet<i64>,
    /// 失败、取消或结算异常、本轮不得清理的库。
    blocked_libraries: HashSet<i64>,
}

/// 流水线协调器。
///
/// `start()` 只生效一次：登记一个编排任务，恢复后把各阶段循环记入可管理的
/// `JoinSet`；`notify_*()` 立即唤醒对应阶段；`shutdown*()` 先发关闭信号再有限等待，
/// 超时强制 abort 并回收全部任务。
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
    /// 生命周期状态（std 互斥锁只做短临界区，不跨 await）。
    lifecycle: std::sync::Mutex<PipelineLifecycle>,
    /// 已启动的阶段循环集合；shutdown 超时时 abort_all 并逐个回收。
    workers: tokio::sync::Mutex<JoinSet<()>>,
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
            lifecycle: std::sync::Mutex::new(PipelineLifecycle::default()),
            workers: tokio::sync::Mutex::new(JoinSet::new()),
        }
    }

    /// 流水线是否启用（管理端据此把无法消费的扫描批次直接结算为失败）。
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// 启动后台轮询：先恢复上次 running 的扫描任务与 scraping 条目，再登记阶段循环。
    ///
    /// 同一实例只接受一次 `start()`：重复调用直接忽略，不会重复创建后台任务。
    /// 恢复与循环登记在同一编排任务中顺序执行，确保队列消费发生在恢复之后；禁用时
    /// 登记“结算未执行扫描任务”的轻量收口循环，避免队列永远停留在 pending。
    pub fn start(self: &Arc<Self>) {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if lifecycle.started {
            info!("流水线已启动，忽略重复 start()");
            return;
        }
        lifecycle.started = true;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let this = self.clone();
        let orchestrator = tokio::spawn(async move { this.run_orchestrator(shutdown_rx).await });
        lifecycle.shutdown_tx = Some(shutdown_tx);
        lifecycle.orchestrator = Some(orchestrator);
        drop(lifecycle);
    }

    /// 通知所有后台任务退出并在默认上限 [`SHUTDOWN_GRACE`] 内回收。
    pub async fn shutdown(&self) {
        self.shutdown_timeout(SHUTDOWN_GRACE).await;
    }

    /// 通知所有后台任务退出并最多等待 `timeout`；超时强制 abort 并逐个 await 回收。
    ///
    /// 覆盖 enabled、disabled、启动恢复中与各阶段等待状态；重复调用幂等。
    /// 被中止的扫描任务若仍为 running，由下次启动恢复重置为 pending。
    pub async fn shutdown_timeout(&self, timeout: Duration) {
        let orchestrator = {
            let mut lifecycle = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(tx) = lifecycle.shutdown_tx.as_ref() {
                let _ = tx.send(true);
            }
            lifecycle.orchestrator.take()
        };
        let deadline = tokio::time::Instant::now() + timeout;
        if let Some(mut orchestrator) = orchestrator {
            match tokio::time::timeout_at(deadline, &mut orchestrator).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) if e.is_cancelled() => {}
                Ok(Err(e)) => warn!(error = %e, "流水线编排任务异常退出"),
                Err(_) => {
                    warn!(
                        timeout_ms = timeout.as_millis(),
                        "流水线启动编排未在时限内退出，强制中止"
                    );
                    orchestrator.abort();
                    let _ = orchestrator.await;
                }
            }
        }
        let mut workers = self.workers.lock().await;
        loop {
            match tokio::time::timeout_at(deadline, workers.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(e))) => {
                    if !e.is_cancelled() {
                        warn!(error = %e, "流水线后台任务异常退出");
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    warn!(
                        timeout_ms = timeout.as_millis(),
                        "流水线关闭等待超时，强制中止并回收后台任务"
                    );
                    workers.abort_all();
                    while let Some(result) = workers.join_next().await {
                        match result {
                            Ok(()) => {}
                            Err(e) if e.is_cancelled() => {}
                            Err(e) => warn!(error = %e, "流水线后台任务异常退出"),
                        }
                    }
                    break;
                }
            }
        }
    }

    /// 后台编排：可取消的启动恢复 → 将阶段循环登记到可管理 `JoinSet`；禁用时登记收口循环。
    async fn run_orchestrator(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        if !self.config.enabled {
            info!("媒体流水线已禁用（pipeline.enabled=false）");
            if *shutdown.borrow() {
                return;
            }
            let this = self.clone();
            let rx = shutdown.clone();
            self.workers
                .lock()
                .await
                .spawn(async move { this.run_disabled_scan_drain(rx).await });
            return;
        }
        let recovery = self.recover_on_startup();
        tokio::pin!(recovery);
        tokio::select! {
            result = &mut recovery => {
                if let Err(e) = result {
                    warn!(error = %e, "启动恢复未完全成功，仍继续消费数据库队列");
                }
            }
            changed = shutdown.changed() => {
                let _ = changed;
                info!("流水线在启动恢复阶段收到关闭请求，停止启动");
                return;
            }
        }
        if *shutdown.borrow() {
            return;
        }
        {
            let mut workers = self.workers.lock().await;
            let scan = {
                let this = self.clone();
                let mut rx = shutdown.clone();
                async move { this.run_scan_loop(&mut rx).await }
            };
            let probe = {
                let this = self.clone();
                let mut rx = shutdown.clone();
                async move { this.run_probe_loop(&mut rx).await }
            };
            let scrape = {
                let this = self.clone();
                let mut rx = shutdown.clone();
                async move { this.run_scrape_loop(&mut rx).await }
            };
            workers.spawn(scan);
            workers.spawn(probe);
            workers.spawn(scrape);
        }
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

    /// 等待阶段唤醒、轮询间隔或关闭通知；返回 false 表示已请求关闭，应退出循环。
    async fn wait_tick(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        wake: &Notify,
        interval: Duration,
    ) -> bool {
        if *shutdown.borrow() {
            return false;
        }
        tokio::select! {
            _ = wake.notified() => true,
            _ = tokio::time::sleep(interval) => true,
            changed = shutdown.changed() => changed.is_ok() && !*shutdown.borrow(),
        }
    }

    /// 禁用收口循环等待入队唤醒或关闭通知；返回 false 表示应退出循环。
    async fn wait_wake_or_shutdown(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        wake: &Notify,
    ) -> bool {
        if *shutdown.borrow() {
            return false;
        }
        tokio::select! {
            _ = wake.notified() => true,
            changed = shutdown.changed() => changed.is_ok() && !*shutdown.borrow(),
        }
    }

    /// 启动恢复：先把上次进程滞留的 running 扫描任务复位 pending，
    /// 再把 scraping 条目复位 pending；两项都完成后返回，供启动编排等待。
    pub async fn recover_on_startup(&self) -> Result<()> {
        let mut first_err: Option<anyhow::Error> = None;
        match scan_job_store::reset_stale_running(&self.db).await {
            Ok(count) if count > 0 => {
                info!(count, "启动恢复：上次 running 扫描任务复位为 pending");
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "启动恢复 running 扫描任务失败");
                first_err = Some(e);
            }
        }
        match item_store::reset_stale_scraping(&self.db).await {
            Ok(count) if count > 0 => {
                info!(count, "启动恢复：scraping 条目复位为 pending");
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "启动恢复 scraping 条目失败");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 把所有尚未执行的扫描任务结算为 failed（流水线禁用时使用）。
    async fn settle_disabled_scans(&self) {
        match scan_job_store::fail_unprocessed(&self.db, PIPELINE_DISABLED_ERROR).await {
            Ok(count) if count > 0 => {
                info!(count, "流水线已禁用，未执行的扫描任务已结算为 failed");
            }
            Ok(_) => {}
            Err(e) => warn!(error = %e, "结算未执行扫描任务失败"),
        }
    }

    /// 禁用流水线时的扫描队列收口：启动时先结算一次遗留任务，之后只在
    /// `notify_scan()` 唤醒（admin / watcher 入队后）时结算，不空轮询写表；
    /// 收到关闭通知立即退出。
    async fn run_disabled_scan_drain(&self, mut shutdown: watch::Receiver<bool>) {
        if *shutdown.borrow() {
            return;
        }
        self.settle_disabled_scans().await;
        while self
            .wait_wake_or_shutdown(&mut shutdown, &self.scan_notify)
            .await
        {
            self.settle_disabled_scans().await;
        }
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

    /// 执行一轮扫描队列：原子领取 pending → 逐任务逐挂载点扫描并结算 → 返回库分类。
    ///
    /// 领取数据库失败返回 None（本轮不做任何清理，避免用不完整状态误删）。
    async fn process_scan_queue(&self) -> Option<ScanQueueRound> {
        let claimed = match scan_job_store::claim_pending(&self.db, 10).await {
            Ok(claimed) => claimed,
            Err(e) => {
                warn!(error = %e, "领取扫描任务失败");
                return None;
            }
        };
        let mut round = ScanQueueRound {
            processed: claimed.len(),
            ..Default::default()
        };
        if claimed.is_empty() {
            return Some(round);
        }
        let stage = ScanStage::with_tmdb_and_yield(
            self.db.clone(),
            self.tmdb_api_key.clone(),
            self.outbound.clone(),
            self.config.scan_yield_every_files,
            self.config.scan_yield_ms,
        );
        for job in claimed {
            match stage.run_claimed_job(&job).await {
                Ok(ScanJobOutcome::Clean) => {
                    round.clean_libraries.insert(job.library_id);
                }
                Ok(ScanJobOutcome::Failed) => {
                    warn!(
                        job_id = job.id,
                        library_id = job.library_id,
                        "扫描任务失败，本轮隔离该库清理"
                    );
                    round.blocked_libraries.insert(job.library_id);
                }
                Ok(ScanJobOutcome::Canceled) => {
                    info!(
                        job_id = job.id,
                        library_id = job.library_id,
                        "扫描任务已取消，本轮跳过该库清理"
                    );
                    round.blocked_libraries.insert(job.library_id);
                }
                Err(e) => {
                    warn!(
                        job_id = job.id,
                        library_id = job.library_id,
                        error = %e,
                        "扫描任务结算失败，本轮隔离该库清理"
                    );
                    round.blocked_libraries.insert(job.library_id);
                }
            }
        }
        // 同一库只要本轮有失败或取消，就不能被同库其它任务或定时兜底清理，并重新计时。
        for library_id in &round.blocked_libraries {
            round.clean_libraries.remove(library_id);
            self.cleanup.forget_library(*library_id);
        }
        Some(round)
    }

    /// 消费一轮数据库扫描队列（领取→逐库逐挂载点扫描→单次终态结算），返回领取任务数。
    ///
    /// 不执行删除检测，供后台循环与定向回归复用；失败与取消的库不计入干净库。
    pub async fn consume_scan_jobs(&self) -> usize {
        match self.process_scan_queue().await {
            Some(round) => round.processed,
            None => 0,
        }
    }

    /// Scan 阶段：处理 pending scan_job，逐个执行目录扫描。
    ///
    /// 定时兜底从本循环启动时刻独立起算，只在到期时推进，不因成功扫描重置。
    /// 每轮收集成功库与隔离库（失败、取消、结算异常）：隔离库本轮不清理并清除缺失
    /// 记录；到期时把全部库合并进成功库（排除隔离库），每库最多检查一次。
    async fn run_scan_loop(&self, shutdown: &mut watch::Receiver<bool>) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let delete_interval = Duration::from_secs(self.config.delete_check_interval_secs.max(60));
        let mut next_delete_check = Instant::now() + delete_interval;

        loop {
            if *shutdown.borrow() {
                break;
            }
            // 先消费队列再等待：启动恢复后立即接管上次遗留的 pending 任务。
            if let Some(round) = self.process_scan_queue().await {
                let mut clean_libraries = round.clean_libraries;
                let blocked_libraries = round.blocked_libraries;

                let now = Instant::now();
                if now >= next_delete_check {
                    // 只在到期时推进时钟；合并全部库（排除本轮隔离库），成功库已去重。
                    next_delete_check = now + delete_interval;
                    match library_store::list_libraries(&self.db).await {
                        Ok(libraries) => {
                            for library in libraries {
                                if !blocked_libraries.contains(&library.id) {
                                    clean_libraries.insert(library.id);
                                }
                            }
                        }
                        Err(e) => warn!(error = %e, "兜底删除检测读取媒体库失败"),
                    }
                }

                for library_id in clean_libraries {
                    if *shutdown.borrow() {
                        break;
                    }
                    match self.detect_deletions_for_library(library_id).await {
                        Ok(count) if count > 0 => {
                            info!(library_id, count, "删除检测清理完成");
                        }
                        Ok(_) => {}
                        Err(e) => warn!(library_id, error = %e, "删除检测失败"),
                    }
                }
            }
            // 领取失败时同样等待下一次唤醒或关闭通知，绝不在未确认状态下借清理误删。
            if !self.wait_tick(shutdown, &self.scan_notify, interval).await {
                break;
            }
        }
    }

    /// Probe 阶段：轮询 media_source.status='pending'（file 协议），并发 ffprobe 回填
    /// metadata/chapters 后置 ok；探测失败置 failed（播放链路不读 status）。
    async fn run_probe_loop(&self, shutdown: &mut watch::Receiver<bool>) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let batch = (self.config.probe_concurrency as i64 * 4).max(8);
        loop {
            if !self.wait_tick(shutdown, &self.probe_notify, interval).await {
                break;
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
    async fn run_scrape_loop(&self, shutdown: &mut watch::Receiver<bool>) {
        let interval = Duration::from_secs(self.config.poll_interval_secs.max(5));
        let batch = self.config.scrape_concurrency as i64;
        // 固定参数阶段只构造一次：Scanner 的 TMDB 客户端由其整个消费者生命周期复用，
        // 连接池不会因每轮重建而丢失。
        let stage = (!self.tmdb_api_key.is_empty()).then(|| {
            ScrapeStage::with_options(
                self.db.clone(),
                self.tmdb_api_key.clone(),
                self.outbound.clone(),
                self.config.scrape_retry_max_attempts,
                self.config.scrape_rate_limit_per_sec,
            )
        });
        loop {
            if !self
                .wait_tick(shutdown, &self.scrape_notify, interval)
                .await
            {
                break;
            }

            let Some(stage) = stage.as_ref() else {
                continue;
            };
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

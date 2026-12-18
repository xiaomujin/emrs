//! Stage 3: Scrape — 单一元数据消费者（原 Identify + Scrape 两阶段合并）。
//!
//! 轮询 `item.scrape_status='pending'` 且 `type IN ('movie','series')`，
//! series 优先于 movie；季/集不单独消费，一律由父级 series 刮削派生回填后级联置态。
//!
//! 状态机（对齐 docs/design-metadata-separation.md）：
//! ```text
//! pending ──条件领取──> scraping ──┬─ 成功 ───────> scraped（子 season/episode 级联）
//!                                  ├─ 无匹配 ─────> none（终态，保留基础 title，条目仍可见）
//!                                  ├─ 网络/API 异常 ── attempts+1 < 上限 → 回 pending（退避重试）
//!                                  │                   └─ 达上限 → failed（终态，级联）
//!                                  └─ 被重新指定 ──> 丢弃旧结果，不覆盖新 pending
//! ```
//! 存量脏 `tmdb_id`（非规范正数）不再进入标题搜索，也不反复 Skipped→pending：
//! 直接记 `failed` 并让错误可见。崩溃恢复：启动时 `scraping` 全部复位为 `pending`
//! （`Pipeline::start` 内执行）。

use std::sync::Arc;

use tracing::{error, info, warn};

use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::scanner::{Scanner, ScrapeOutcome, ScrapeStats};
use emrs_infra::stores::item_store::{self, PendingScrapeRow};
use emrs_infra::stores::scrape_store::{self, TmdbIdKind};

/// 元数据刮削阶段：统一消费 pending 的 movie/series 条目。
pub struct ScrapeStage {
    db: Arc<Db>,
    scanner: Scanner,
    /// 失败重试上限（网络/API 异常类），达到即转 failed 终态。
    retry_max_attempts: u64,
}

impl ScrapeStage {
    pub fn new(db: Arc<Db>, tmdb_api_key: String, outbound: Arc<Outbound>) -> Self {
        Self::with_options(db, tmdb_api_key, outbound, 5, 20)
    }

    /// 完整构造：`retry_max_attempts` 为异常重试上限；
    /// `rate_limit_per_sec` 进进程级 TMDB 限速（0 不限速）。
    pub fn with_options(
        db: Arc<Db>,
        tmdb_api_key: String,
        outbound: Arc<Outbound>,
        retry_max_attempts: u64,
        rate_limit_per_sec: u32,
    ) -> Self {
        let scanner = Scanner::with_rate(db.clone(), tmdb_api_key, outbound, rate_limit_per_sec);
        Self {
            db,
            scanner,
            retry_max_attempts,
        }
    }

    /// 消费一批 pending 条目（series 优先于 movie；子级从不入队）。
    ///
    /// 所有状态迁移都带身份守卫（仍为领取时的状态与 `tmdb_id`），数据库写失败会
    /// 记录错误并反映到统计中；已被重新指定的过期结果绝不覆盖新指定。
    pub async fn run_pending(&self, batch_size: i64) -> ScrapeStats {
        let mut stats = ScrapeStats::default();
        // 领取 pending 批次（series 优先），委托 item_store（scrape 写路径属主）。
        let rows = item_store::claim_pending_scrape(&self.db, batch_size).await;

        for row in rows {
            let PendingScrapeRow {
                id,
                title,
                item_type,
                date_air,
                tmdb_id: tmdb_id_raw,
                attempts: attempt_no,
            } = row;
            let is_movie = item_type == "movie";
            let claimed = scrape_store::classify_tmdb_id(tmdb_id_raw.as_deref());

            // 旧库脏值：不请求网络、不再回 pending，直接落明确 failed 终态。
            if claimed == TmdbIdKind::Invalid {
                match scrape_store::fail_invalid_tmdb(&self.db, id, tmdb_id_raw.as_deref()).await {
                    Ok(true) => {
                        stats.failed += 1;
                        error!(
                            item_id = id,
                            item_type = %item_type,
                            title = %title,
                            tmdb_id = %tmdb_id_raw.as_deref().unwrap_or(""),
                            "存量 tmdb_id 非规范正数，直接置 failed，不再请求或重试"
                        );
                        if !is_movie {
                            self.cascade_children(id, "failed").await;
                        }
                    }
                    Ok(false) => {
                        stats.superseded += 1;
                        warn!(item_id = id, "条目已被重新指定，忽略过期的无效 tmdb_id");
                    }
                    Err(e) => {
                        stats.failed += 1;
                        error!(item_id = id, error = %e, "写入无效 tmdb_id 的 failed 状态失败");
                    }
                }
                continue;
            }

            // 取件打标：仅当仍为 pending 且 tmdb_id 未变时置 scraping。
            match scrape_store::mark_scraping(&self.db, id, claimed, tmdb_id_raw.as_deref()).await {
                Ok(true) => {}
                Ok(false) => {
                    stats.superseded += 1;
                    warn!(item_id = id, "条目已被重新指定或领取，跳过过期刮削");
                    continue;
                }
                Err(e) => {
                    stats.failed += 1;
                    error!(item_id = id, error = %e, "标记 scraping 失败，保留 pending 待下轮");
                    continue;
                }
            }
            let started = std::time::Instant::now();

            let year = date_air
                .as_deref()
                .and_then(|d| d.get(..4))
                .and_then(|y| y.parse().ok());

            // 已有合法 tmdb_id（NFO 写入 / 手动指定）→ 按 ID 快路径；否则搜索路径
            let outcome = match (is_movie, claimed) {
                (true, TmdbIdKind::Valid(tmdb_id)) => {
                    self.scanner.scrape_movie_by_tmdb(id, tmdb_id, &title).await
                }
                (false, TmdbIdKind::Valid(tmdb_id)) => {
                    self.scanner.scrape_tv_by_tmdb(id, tmdb_id, &title).await
                }
                (true, TmdbIdKind::Missing) => {
                    self.scanner.scrape_movie(id, &title, year, false).await
                }
                (false, TmdbIdKind::Missing) => self.scanner.scrape_tv(id, &title, false).await,
                (_, TmdbIdKind::Invalid) => unreachable!("非法 tmdb_id 已在上方结束"),
            };

            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match outcome {
                ScrapeOutcome::Scraped => {
                    stats.scraped += 1;
                    info!(
                        item_id = id,
                        item_type = %item_type,
                        title = %title,
                        tmdb_id = tmdb_id_raw.as_deref().unwrap_or(""),
                        outcome = "scraped",
                        attempts = attempt_no,
                        duration_ms,
                        "scrape 完成"
                    );
                    // 季/集由父级派生回填完成，级联置 scraped（虚拟行本就是 scraped，幂等）
                    if !is_movie {
                        self.cascade_children(id, "scraped").await;
                    }
                }
                ScrapeOutcome::Superseded => {
                    // 期间被手动识别/改写：守卫已拒绝旧写入，新 pending 留给下一轮。
                    stats.superseded += 1;
                    warn!(
                        item_id = id,
                        item_type = %item_type,
                        title = %title,
                        duration_ms,
                        "刮削期间条目被重新指定，丢弃过期结果"
                    );
                }
                ScrapeOutcome::Skipped => {
                    // 未发出有效请求（如无 key 或已有 ID 跳过）：按异常计次有界重试，
                    // 达上限转 failed；不再无条件复位 pending 造成无限循环。
                    let next = self.retry_status(attempt_no);
                    match scrape_store::finish_scrape(&self.db, id, claimed, next, true).await {
                        Ok(true) => {
                            stats.failed += 1;
                            warn!(
                                item_id = id,
                                item_type = %item_type,
                                title = %title,
                                outcome = next,
                                attempts = attempt_no.saturating_add(1),
                                duration_ms,
                                "scrape 返回 Skipped，按失败计次有界重试"
                            );
                            if !is_movie && next == "failed" {
                                self.cascade_children(id, "failed").await;
                            }
                        }
                        Ok(false) => {
                            stats.superseded += 1;
                            warn!(item_id = id, "条目已被重新指定，忽略过期的 Skipped 状态");
                        }
                        Err(e) => {
                            stats.failed += 1;
                            error!(item_id = id, error = %e, "写入 Skipped 重试状态失败");
                        }
                    }
                }
                ScrapeOutcome::NotFound => {
                    // 业务性无匹配：终态 none，条目保留基础信息照常可见可播
                    match scrape_store::finish_scrape(&self.db, id, claimed, "none", false).await {
                        Ok(true) => {
                            stats.none += 1;
                            info!(
                                item_id = id,
                                item_type = %item_type,
                                title = %title,
                                outcome = "none",
                                duration_ms,
                                "TMDB 未找到匹配"
                            );
                            if !is_movie {
                                self.cascade_children(id, "none").await;
                            }
                        }
                        Ok(false) => {
                            stats.superseded += 1;
                            warn!(item_id = id, "条目已被重新指定，忽略过期的未匹配结果");
                        }
                        Err(e) => {
                            stats.failed += 1;
                            error!(item_id = id, error = %e, "写入未匹配状态 none 失败");
                        }
                    }
                }
                ScrapeOutcome::Failed => {
                    // 网络/API 异常类：attempts+1，未达上限保持 pending 退避重试，
                    // 达上限转 failed 终态（series 同时级联子级）
                    let next = self.retry_status(attempt_no);
                    match scrape_store::finish_scrape(&self.db, id, claimed, next, true).await {
                        Ok(true) => {
                            stats.failed += 1;
                            warn!(
                                item_id = id,
                                item_type = %item_type,
                                title = %title,
                                outcome = next,
                                attempts = attempt_no.saturating_add(1),
                                duration_ms,
                                "scrape 异常重试"
                            );
                            if !is_movie && next == "failed" {
                                self.cascade_children(id, "failed").await;
                            }
                        }
                        Ok(false) => {
                            stats.superseded += 1;
                            warn!(item_id = id, "条目已被重新指定，忽略过期的失败状态");
                        }
                        Err(e) => {
                            stats.failed += 1;
                            error!(item_id = id, error = %e, "写入刮削失败重试状态失败");
                        }
                    }
                }
            }
        }
        stats
    }

    /// 异常/跳过后的下一状态：本次为第 `attempt_no + 1` 次尝试，达到上限转 failed。
    fn retry_status(&self, attempt_no: i64) -> &'static str {
        let tries = u64::try_from(attempt_no)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        if tries >= self.retry_max_attempts {
            "failed"
        } else {
            "pending"
        }
    }

    /// 把 series 的直属 season 与 episode 批量置为给定状态；写失败记录错误（可观测）。
    async fn cascade_children(&self, series_id: i64, status: &str) {
        if let Err(e) = item_store::cascade_scrape_status(&self.db, series_id, status).await {
            error!(series_id, status, error = %e, "刮削状态级联写入失败");
        }
    }
}

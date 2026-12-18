//! Stage 2: Probe — 轮询 media_source.status='pending'，经统一 Scanner 流程调 ffprobe
//! 写 `media_source.metadata`/`chapters` 后置 'ok'；失败按历史结果保护规则置 'failed'
//! 或保留好结果（播放链路不读 status，failed 行照常 DirectPlay；重扫或 admin force 可复位）。
//! 仅处理 protocol='file' 的本地源（http/strm 直链由播放期后台回填）。

use std::sync::Arc;

use tokio::task::JoinSet;
use tracing::{debug, warn};

use emrs_infra::db::Db;
use emrs_infra::probe::DEFAULT_PROBE_TIMEOUT;
use emrs_infra::scanner::{ProbeOutcome, Scanner};
use emrs_infra::stores::media_store;

/// 探测阶段：轮询 status='pending' 的 media_source，调 ffprobe 写 `media_source.metadata`。
pub struct ProbeStage {
    db: Arc<Db>,
    /// 单批并发度（默认 2，即同时在飞的 ffprobe 进程数上限）。
    concurrency: usize,
    /// 批次之间让出写锁的毫秒（0 关闭）。见 `run_pending`。
    yield_ms: u64,
}

impl ProbeStage {
    pub fn new(db: Arc<Db>) -> Self {
        Self {
            db,
            concurrency: 2,
            yield_ms: 0,
        }
    }

    /// 指定并发度（pipeline 配置 probe_concurrency）。
    pub fn with_concurrency(db: Arc<Db>, concurrency: usize) -> Self {
        Self {
            db,
            concurrency: concurrency.max(1),
            yield_ms: 0,
        }
    }

    /// 指定并发度 + 批次间让出写锁毫秒（pipeline 配置 probe_yield_ms）。
    pub fn with_concurrency_and_yield(db: Arc<Db>, concurrency: usize, yield_ms: u64) -> Self {
        Self {
            db,
            concurrency: concurrency.max(1),
            yield_ms,
        }
    }

    /// 轮询 pending 的本地媒体源并发探测。返回 (总数, 成功, 失败)。
    pub async fn run_pending(&self, batch_size: i64) -> (usize, usize, usize) {
        let source_ids = match media_store::list_pending_file_source_ids(&self.db, batch_size).await
        {
            Ok(ids) => ids,
            Err(error) => {
                warn!(error = %error, "读取待探测本地源失败");
                return (0, 0, 0);
            }
        };
        if source_ids.is_empty() {
            return (0, 0, 0);
        }
        debug!(pending = source_ids.len(), "probe 待探测队列已读取");

        let mut total = 0usize;
        let mut ok_count = 0usize;
        let mut fail_count = 0usize;

        // 按 concurrency 分块并发：块内 JoinSet 齐发、块间串行；ffprobe 进程另有
        // 全局共享 semaphore，覆盖自动、手动与播放回填，不会随调用方数量无限启动。
        for chunk in source_ids.chunks(self.concurrency) {
            let mut set = JoinSet::new();
            for &ms_id in chunk {
                let db = self.db.clone();
                set.spawn(async move {
                    // probe 不触 TMDB，Scanner key 恒空
                    let scanner = Scanner::new(db, String::new());
                    let outcome = scanner
                        .probe_pending_media_source(ms_id, DEFAULT_PROBE_TIMEOUT)
                        .await;
                    (ms_id, outcome)
                });
            }
            while let Some(res) = set.join_next().await {
                match res {
                    Ok((_, Ok(ProbeOutcome::Updated | ProbeOutcome::Unchanged))) => {
                        total += 1;
                        ok_count += 1;
                    }
                    Ok((_, Ok(ProbeOutcome::Failed | ProbeOutcome::Missing))) => {
                        total += 1;
                        fail_count += 1;
                    }
                    Ok((ms_id, Ok(ProbeOutcome::Superseded))) => {
                        total += 1;
                        debug!(media_source_id = ms_id, "probe 结果因源已变更而跳过");
                    }
                    Ok((ms_id, Err(error))) => {
                        total += 1;
                        fail_count += 1;
                        warn!(media_source_id = ms_id, error = %error, "probe 落库失败");
                    }
                    Err(error) => warn!(error = %error, "probe 任务异常"),
                }
            }

            // 批次之间仍让出写锁给认证/HTTP 读，但不再每小批次强制截断 WAL。
            if self.yield_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.yield_ms)).await;
            }
        }

        if total > 0 {
            debug!(total, ok = ok_count, failed = fail_count, "probe 批次完成");
        }
        (total, ok_count, fail_count)
    }
}

//! `scan_job` 表的唯一属主：目录扫描任务的状态机持久化。
//!
//! 生命周期：`pending → running → done|failed|canceled`。数据库是唯一状态来源：
//! 一次管理端扫描请求在单事务内按库写入共享 `batch_id` 的多行任务；消费方用
//! `WHERE status = 'pending'` 条件领取，全部挂载点处理完后一次性写入终态、计数与
//! 错误详情；取消把未终态行置为 `canceled`，其余写入只接受仍处于 `running` 的行，
//! 因而取消不会被旧快照或收尾覆盖。计数由调用方（importer 阶段）从 `ScanStats`
//! 折算成 i64 传入，store 不依赖 importer 类型，保持数据访问层的下游纯净。

use anyhow::{Context, Result, bail};

use super::insert;
use crate::db::Db;

/// 任务尚未被领取。
pub const STATUS_PENDING: &str = "pending";
/// 任务已被原子领取，正在执行。
pub const STATUS_RUNNING: &str = "running";
/// 任务全部挂载点成功完成。
pub const STATUS_DONE: &str = "done";
/// 任务存在路径、错误统计或数据库失败。
pub const STATUS_FAILED: &str = "failed";
/// 用户取消了尚未终态的任务。
pub const STATUS_CANCELED: &str = "canceled";

/// 新建扫描批次的结果：批次 UUID 与按库创建的行 id。
#[derive(Debug, Clone)]
pub struct CreatedScanBatch {
    /// 同批所有 `scan_job` 行共享的 UUID 字符串。
    pub batch_id: String,
    /// 与调用方传入的媒体库顺序一一对应的任务行 id。
    pub job_ids: Vec<i64>,
}

/// 一次终态结算要写入的累计计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanJobCounts {
    /// 已处理完成的挂载点数（`scan_path` 成功返回的挂载点个数，含统计中报告 errors 的挂载点）。
    pub scanned_dirs: i64,
    /// 新增条目数（电影 + 剧集 + 单集）。
    pub added: i64,
    /// 扫描到的媒体源数（旧口径写入 `updated_items`）。
    pub updated: i64,
}

/// [`pending`] 的行类型（裁定 C10 命名化）；`batch_id` 对旧行为 NULL。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PendingScanJobRow {
    /// 任务行 id。
    pub id: i64,
    /// 所属媒体库 id。
    pub library_id: i64,
    /// 触发来源（admin / watch / manual 等）。
    pub triggered_by: String,
    /// 批次 UUID；迁移前的旧行为 NULL。
    pub batch_id: Option<String>,
}

/// [`claim_pending`] 返回的已领取任务（行已置 `running`）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClaimedScanJob {
    /// 任务行 id。
    pub id: i64,
    /// 所属媒体库 id。
    pub library_id: i64,
    /// 触发来源。
    pub triggered_by: String,
    /// 批次 UUID；旧行为 NULL。
    pub batch_id: Option<String>,
}

/// 按批次读取到的 `scan_job` 行（含媒体库展示名）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScanJobBatchRow {
    /// 任务行 id。
    pub id: i64,
    /// 所属媒体库 id。
    pub library_id: i64,
    /// 媒体库当前名称；库已被删除时为 None。
    pub library_name: Option<String>,
    /// 数据库状态：pending/running/done/failed/canceled。
    pub status: String,
    /// 触发来源。
    pub triggered_by: String,
    /// 首次进入 running 的时间。
    pub started_at: Option<String>,
    /// 进入终态的时间。
    pub finished_at: Option<String>,
    /// 新增条目计数。
    pub added_items: i64,
    /// 媒体源计数。
    pub updated_items: i64,
    /// 错误详情（仅失败行）。
    pub error: Option<String>,
    /// 任务创建时间。
    pub created_at: String,
}

/// 扫描批次的聚合状态（管理端 GET 的 status 取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanBatchState {
    /// 仍有 pending/running 行。
    Running,
    /// 全部行 done。
    Completed,
    /// 无活动行且至少一行 failed。
    Failed,
    /// 无活动、无失败且至少一行 canceled。
    Cancelled,
}

impl ScanBatchState {
    /// 对外 JSON 的状态字符串（与内存 `JobView` 的 cancelled 拼写兼容）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否已经结束（非 running）。
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }
}

/// 一个扫描批次的聚合视图：状态、根展示名、媒体数、失败数与错误详情。
#[derive(Debug, Clone)]
pub struct ScanBatchStatus {
    /// 批次 UUID 字符串。
    pub batch_id: String,
    /// 聚合后的批次状态。
    pub state: ScanBatchState,
    /// 同批全部任务行（按 id 升序）。
    pub jobs: Vec<ScanJobBatchRow>,
    /// 各行的媒体库展示名（与 jobs 顺序一致）。
    pub roots: Vec<String>,
    /// 非取消行的 `updated_items` 之和（媒体数）。
    pub media: i64,
    /// 失败行数量。
    pub errors: i64,
    /// 是否存在被取消的行。
    pub canceled: bool,
    /// 正在执行的行数（进度文案用）。
    pub running: usize,
    /// 仍在排队的行数（进度文案用）。
    pub pending: usize,
    /// 失败行的错误详情拼接；非 failed 状态为 None。
    pub error: Option<String>,
    /// 最早一行的创建时间。
    pub created_at: String,
    /// 终态时各行的最晚结束时间；运行中为 None。
    pub finished_at: Option<String>,
}

impl ScanBatchStatus {
    /// 由同批行计算聚合状态；空行返回 None（未知批次）。
    fn from_rows(batch_id: &str, jobs: Vec<ScanJobBatchRow>) -> Option<Self> {
        let first = jobs.first()?;
        let created_at = jobs
            .iter()
            .map(|row| row.created_at.clone())
            .min()
            .unwrap_or_else(|| first.created_at.clone());
        let running = jobs
            .iter()
            .filter(|row| row.status == STATUS_RUNNING)
            .count();
        let pending = jobs
            .iter()
            .filter(|row| row.status == STATUS_PENDING)
            .count();
        let failed = jobs
            .iter()
            .filter(|row| row.status == STATUS_FAILED)
            .count();
        let canceled = jobs
            .iter()
            .filter(|row| row.status == STATUS_CANCELED)
            .count();
        let state = if running + pending > 0 {
            ScanBatchState::Running
        } else if failed > 0 {
            ScanBatchState::Failed
        } else if canceled > 0 {
            ScanBatchState::Cancelled
        } else {
            ScanBatchState::Completed
        };
        let roots: Vec<String> = jobs
            .iter()
            .map(|row| {
                row.library_name
                    .clone()
                    .unwrap_or_else(|| format!("library {}", row.library_id))
            })
            .collect();
        let media = jobs
            .iter()
            .filter(|row| row.status != STATUS_CANCELED)
            .map(|row| row.updated_items)
            .sum();
        let error = (state == ScanBatchState::Failed).then(|| {
            jobs.iter()
                .filter(|row| row.status == STATUS_FAILED)
                .map(|row| {
                    let who = row
                        .library_name
                        .clone()
                        .unwrap_or_else(|| format!("library {}", row.library_id));
                    let detail = row.error.clone().unwrap_or_else(|| "扫描失败".to_string());
                    format!("{who}: {detail}")
                })
                .collect::<Vec<_>>()
                .join("; ")
        });
        let finished_at = if state.is_terminal() {
            jobs.iter().filter_map(|row| row.finished_at.clone()).max()
        } else {
            None
        };
        Some(Self {
            batch_id: batch_id.to_string(),
            state,
            jobs,
            roots,
            media,
            errors: failed as i64,
            canceled: canceled > 0,
            running,
            pending,
            error,
            created_at,
            finished_at,
        })
    }
}

/// 在单事务内按库创建共享 `batch_id` 的 pending 扫描任务；任一插入失败整批回滚。
///
/// `library_ids` 不应为空（空批次没有可查询的行，直接返回错误）。
pub async fn create_batch(
    db: &Db,
    library_ids: &[i64],
    triggered_by: &str,
) -> Result<CreatedScanBatch> {
    if library_ids.is_empty() {
        bail!("创建扫描批次至少需要一个媒体库");
    }
    let batch_id = uuid::Uuid::new_v4().to_string();
    let now = emrs_core::emby::format_time_now();
    let mut tx = db.pool().begin().await.context("开启扫描批次事务失败")?;
    let mut job_ids = Vec::with_capacity(library_ids.len());
    for library_id in library_ids {
        let id = insert::insert_returning_id(
            &mut *tx,
            db.dialect(),
            "INSERT INTO scan_job (library_id, status, triggered_by, created_at, batch_id) \
             VALUES ($1, 'pending', $2, $3, $4) RETURNING id",
            "INSERT INTO scan_job (library_id, status, triggered_by, created_at, batch_id) \
             VALUES (?, 'pending', ?, ?, ?)",
            |q| {
                q.bind(library_id)
                    .bind(triggered_by)
                    .bind(&now)
                    .bind(&batch_id)
            },
        )
        .await
        .context("创建扫描任务 scan_job 失败")?;
        job_ids.push(id);
    }
    tx.commit().await.context("提交扫描批次事务失败")?;
    Ok(CreatedScanBatch { batch_id, job_ids })
}

/// 创建单条 pending 扫描任务（watcher 等旧入口的兼容接口）。
///
/// 新行同样拥有独立批次 UUID，可被 [`batch_status`] 按该 UUID 读取；返回任务行 id。
pub async fn create(db: &Db, library_id: i64, triggered_by: &str) -> Result<i64> {
    let created = create_batch(db, &[library_id], triggered_by).await?;
    created
        .job_ids
        .first()
        .copied()
        .context("创建扫描任务未返回 id")
}

/// 查询待处理任务（status='pending'，按创建先后，最多 10 条）。
///
/// 只作只读快照；真正领取必须调用 [`claim_pending`] / [`claim_job`] 的条件更新。
pub async fn pending(db: &Db) -> Vec<PendingScanJobRow> {
    sqlx::query_as::<_, PendingScanJobRow>(
        "SELECT id, library_id, triggered_by, batch_id FROM scan_job \
         WHERE status = 'pending' ORDER BY created_at ASC, id ASC LIMIT 10",
    )
    .fetch_all(db.pool())
    .await
    .unwrap_or_default()
}

/// 原子领取最多 `limit` 条 pending 任务：先只读选出候选，再在一个短事务内逐条
/// `WHERE status='pending'` 条件更新为 running。
///
/// 候选查询在事务外（不持锁扫描）；更新事务只做条件写，任何数据库错误整批回滚。
/// 未抢到的行（已被其它消费者领取或已取消）静默跳过，不会被改回 running。
pub async fn claim_pending(db: &Db, limit: i64) -> Result<Vec<ClaimedScanJob>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT id, library_id, triggered_by, batch_id FROM scan_job \
         WHERE status = 'pending' ORDER BY created_at ASC, id ASC LIMIT {}",
        limit
    );
    let candidates = sqlx::query_as::<_, PendingScanJobRow>(&sql)
        .fetch_all(db.pool())
        .await
        .context("查询待领取扫描任务失败")?;
    let mut tx = db.pool().begin().await.context("开启扫描领取事务失败")?;
    let mut claimed: Vec<ClaimedScanJob> = Vec::with_capacity(candidates.len());
    for row in candidates {
        let now = emrs_core::emby::format_time_now();
        let result = sqlx::query(
            "UPDATE scan_job SET status = 'running', started_at = COALESCE(started_at, ?) \
             WHERE id = ? AND status = 'pending'",
        )
        .bind(&now)
        .bind(row.id)
        .execute(&mut *tx)
        .await
        .context("领取扫描任务失败")?;
        if result.rows_affected() == 1 {
            claimed.push(ClaimedScanJob {
                id: row.id,
                library_id: row.library_id,
                triggered_by: row.triggered_by,
                batch_id: row.batch_id,
            });
        }
    }
    tx.commit().await.context("提交扫描领取事务失败")?;
    Ok(claimed)
}

/// 按 id 原子领取单条 pending 任务；已取消或已被领取时返回 false。
pub async fn claim_job(db: &Db, job_id: i64) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let result = sqlx::query(
        "UPDATE scan_job SET status = 'running', started_at = COALESCE(started_at, ?) \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(&now)
    .bind(job_id)
    .execute(db.pool())
    .await
    .context("领取扫描任务失败")?;
    Ok(result.rows_affected() == 1)
}

/// 读取单条任务当前状态；行不存在返回 None。
pub async fn status_of(db: &Db, job_id: i64) -> Result<Option<String>> {
    sqlx::query_scalar::<_, String>("SELECT status FROM scan_job WHERE id = ?")
        .bind(job_id)
        .fetch_optional(db.pool())
        .await
        .context("读取扫描任务状态失败")
}

/// 一次性写入终态、计数与错误详情；仅当该行仍为 running 时生效。
///
/// 返回是否写入成功：false 表示任务已被取消或被其它路径结算，调用方不得再视为成功。
/// `status` 只接受 `done` 或 `failed`；取消由 [`cancel_batch`] 写入，不走本函数。
pub async fn finish(
    db: &Db,
    job_id: i64,
    status: &str,
    counts: ScanJobCounts,
    error: Option<&str>,
) -> Result<bool> {
    if status != STATUS_DONE && status != STATUS_FAILED {
        bail!("扫描任务终态只能是 done 或 failed: {status}");
    }
    let now = emrs_core::emby::format_time_now();
    let result = sqlx::query(
        "UPDATE scan_job SET status = ?, finished_at = ?, scanned_dirs = ?, \
         added_items = ?, updated_items = ?, error = ? \
         WHERE id = ? AND status = 'running'",
    )
    .bind(status)
    .bind(&now)
    .bind(counts.scanned_dirs)
    .bind(counts.added)
    .bind(counts.updated)
    .bind(error)
    .bind(job_id)
    .execute(db.pool())
    .await
    .context("写入扫描任务终态失败")?;
    Ok(result.rows_affected() == 1)
}

/// 取消整个批次中尚未终态的行（pending 或 running 置 canceled 并记 finished_at）。
///
/// 返回是否有行被取消；全部已完成/已取消或未知批次返回 false。
pub async fn cancel_batch(db: &Db, batch_id: &str) -> Result<bool> {
    let now = emrs_core::emby::format_time_now();
    let result = sqlx::query(
        "UPDATE scan_job SET status = 'canceled', finished_at = ? \
         WHERE batch_id = ? AND status IN ('pending', 'running')",
    )
    .bind(&now)
    .bind(batch_id)
    .execute(db.pool())
    .await
    .context("取消扫描批次失败")?;
    Ok(result.rows_affected() > 0)
}

/// 把指定批次中尚未终态的行批量置 failed 并写错误详情（流水线禁用等未执行场景）。
pub async fn fail_batch(db: &Db, batch_id: &str, error: &str) -> Result<u64> {
    let now = emrs_core::emby::format_time_now();
    let result = sqlx::query(
        "UPDATE scan_job SET status = 'failed', finished_at = ?, error = ? \
         WHERE batch_id = ? AND status IN ('pending', 'running')",
    )
    .bind(&now)
    .bind(error)
    .bind(batch_id)
    .execute(db.pool())
    .await
    .context("结算未执行扫描批次失败")?;
    Ok(result.rows_affected())
}

/// 把所有 pending/running 任务置 failed 并写错误详情（禁用流水线时避免永远 pending）。
pub async fn fail_unprocessed(db: &Db, error: &str) -> Result<u64> {
    let now = emrs_core::emby::format_time_now();
    let result = sqlx::query(
        "UPDATE scan_job SET status = 'failed', finished_at = ?, error = ? \
         WHERE status IN ('pending', 'running')",
    )
    .bind(&now)
    .bind(error)
    .execute(db.pool())
    .await
    .context("结算未执行扫描任务失败")?;
    Ok(result.rows_affected())
}

/// 启动恢复：把上次进程滞留在 running 的任务复位为 pending 并清空半截统计。
///
/// 只在启动消费队列之前调用；返回恢复的行数。
pub async fn reset_stale_running(db: &Db) -> Result<u64> {
    let result = sqlx::query(
        "UPDATE scan_job SET status = 'pending', started_at = NULL, finished_at = NULL, \
         scanned_dirs = 0, added_items = 0, updated_items = 0, error = NULL \
         WHERE status = 'running'",
    )
    .execute(db.pool())
    .await
    .context("恢复上次 running 扫描任务失败")?;
    Ok(result.rows_affected())
}

/// 按批次 UUID 读取同批全部任务行（按 id 升序，含媒体库当前名称）。
pub async fn batch_rows(db: &Db, batch_id: &str) -> Result<Vec<ScanJobBatchRow>> {
    sqlx::query_as::<_, ScanJobBatchRow>(
        "SELECT j.id, j.library_id, l.name AS library_name, j.status, j.triggered_by, \
         j.started_at, j.finished_at, j.added_items, j.updated_items, j.error, j.created_at \
         FROM scan_job j LEFT JOIN library l ON l.id = j.library_id \
         WHERE j.batch_id = ? ORDER BY j.id ASC",
    )
    .bind(batch_id)
    .fetch_all(db.pool())
    .await
    .context("读取扫描批次失败")
}

/// 按批次 UUID 读取聚合状态；未知批次（没有同批行）返回 None。
pub async fn batch_status(db: &Db, batch_id: &str) -> Result<Option<ScanBatchStatus>> {
    let rows = batch_rows(db, batch_id).await?;
    Ok(ScanBatchStatus::from_rows(batch_id, rows))
}

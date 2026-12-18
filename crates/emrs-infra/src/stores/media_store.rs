//! media_source / external_subtitle 读写、get_playback_info 组装。
//!
//! 新表 `media_source` 替代旧 `video_media`；`external_subtitle` 替代旧
//! `video_subtitle`（只存外部字幕，内嵌流走 `media_source.metadata` JSON）。
//! PlaybackInfo 输出 [`super::MediaSourceRow`]；取流按 uuid 查 [`PlaybackSourceRow`]，
//! DTO 层经 [`list_external_subtitles`] 一次批取多源外挂字幕后再组装。

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::MediaSourceRow;
use crate::db::{Db, Dialect};

/// 单个媒体流信息（存入 `media_source.metadata`，输出到 Emby `MediaStreams`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreamInfo {
    /// "Video" | "Audio" | "Subtitle"
    pub stream_type: String,
    /// 编码名（h264/hevc/ac3/aac/ass…）
    pub codec: String,
    /// ffprobe 全局流索引（视频0/音频1/字幕2…）
    pub index: Option<i64>,
    /// 显示标题（Emby DisplayTitle；如视频 "1080p hevc"、字幕 "JPSC (ass)"）
    pub title: Option<String>,
    /// 语言代码（如 jpn/chi/eng）
    pub language: Option<String>,
    /// 视频宽（像素）
    pub width: Option<i64>,
    /// 视频高（像素）
    pub height: Option<i64>,
    /// 帧率（fps）
    pub frame_rate: Option<f64>,
    /// 码率（bit/s）
    pub bit_rate: Option<i64>,
    /// 像素格式（如 yuv420p10le）
    pub pixel_format: Option<String>,
    /// 音频声道数
    pub channels: Option<i64>,
    /// 音频采样率（Hz）
    pub sample_rate: Option<i64>,
    /// 音频采样位数
    pub bit_depth: Option<i64>,
    /// 原色（如 bt709）
    pub color_primaries: Option<String>,
    /// 色彩空间（如 bt709）
    pub color_space: Option<String>,
    /// 色彩转换（如 bt709）
    pub color_transfer: Option<String>,
    /// 长宽比（如 16:9）
    pub display_aspect_ratio: Option<String>,
    /// 默认流标记
    pub is_default: Option<bool>,
    /// 强制标记（字幕）
    pub is_forced: Option<bool>,
    /// 编码档次（视频 High/Main 10、音频 LC…）
    pub profile: Option<String>,
    /// 编码级别（h264 50 表示 5.0、hevc 120 表示 12.0）
    pub level: Option<i64>,
    /// 参考帧数
    pub refs: Option<i64>,
    /// 是否隔行扫描（由 field_order 推断）
    pub is_interlaced: Option<bool>,
    /// 时间基（如 1/1000、1/90000）
    pub time_base: Option<String>,
    /// 音频声道布局（如 stereo、5.1）
    pub channel_layout: Option<String>,
    /// 像素宽高比（如 1:1；非 1:1 视为变形 IsAnamorphic）
    pub sample_aspect_ratio: Option<String>,
    /// h264 是否 AVC 封装（决定 NalLengthSize）
    pub is_avc: Option<bool>,
}

/// 批量查询多个 item 的视频分辨率（width/height），列表端点顶层输出用。
///
/// 从 `media_source.metadata`（ffprobe JSONB）解析首个 `Video` 流的宽高；
/// 一个 item 多源时取首源（`ORDER BY id` + map insert-if-absent）。空输入返回空 map。
/// 与 emrs-server `emby/dto` 内 `media_streams_json` 同源解析逻辑，不在 SQL 里
/// 做 JSON 提取（SQLite/MySQL/PG 函数分歧）。
pub async fn video_dims_batch(
    db: &Db,
    item_ids: &[i64],
) -> Result<HashMap<i64, (Option<i64>, Option<i64>)>> {
    let mut out: HashMap<i64, (Option<i64>, Option<i64>)> = HashMap::new();
    if item_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", item_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT item_id, metadata FROM media_source \
         WHERE item_id IN ({placeholders}) ORDER BY id"
    );
    let mut q = sqlx::query_as::<_, (i64, Option<String>)>(&sql);
    for id in item_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(db.pool()).await.context("video_dims_batch")?;
    for (item_id, metadata) in rows {
        if out.contains_key(&item_id) {
            continue; // 首源胜出
        }
        let dims = metadata
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| serde_json::from_str::<Vec<StreamInfo>>(s).ok())
            .and_then(|list| list.into_iter().find(|s| s.stream_type == "Video"))
            .map(|v| (v.width, v.height));
        if let Some(d) = dims {
            out.insert(item_id, d);
        }
    }
    Ok(out)
}

/// 查询 PlaybackInfo（媒体源信息，单版本）。
///
/// 新表 `media_source` 统一挂 `item_id`（不再区分 video_list_id / video_episode_id）；
/// 旧 `file_metadata` → `media_source.metadata`，`file_chapters` → `media_source.chapters`。
/// 返回该 item 的首条 media_source 行；多版本用 [`list_media_sources`]。
pub async fn get_playback_info(db: &Db, item_id: i64) -> Result<Option<MediaSourceRow>> {
    let row = sqlx::query_as::<_, MediaSourceRow>(
        "SELECT ms.uuid, ms.name, ms.file_size, ms.file_duration AS file_second, \
                ms.container AS file_container, \
                CASE ms.protocol WHEN 'file' THEN 'local' WHEN 'strm' THEN 'strm' \
                                 ELSE ms.protocol END AS path_type, \
                COALESCE(ms.path, ms.remote_path) AS path_url, \
                ms.metadata AS file_metadata, ms.chapters AS file_chapters, \
                ms.item_id, ms.id AS media_id \
         FROM media_source ms \
         WHERE ms.item_id = ? \
         ORDER BY ms.id LIMIT 1",
    )
    .bind(item_id)
    .fetch_optional(db.pool())
    .await
    .context("get_playback_info")?;
    Ok(row)
}

/// 查询 item 的所有 media_source 行（多版本 PlaybackInfo 用）。
pub async fn list_media_sources(db: &Db, item_id: i64) -> Result<Vec<MediaSourceRow>> {
    let rows = sqlx::query_as::<_, MediaSourceRow>(
        "SELECT ms.uuid, ms.name, ms.file_size, ms.file_duration AS file_second, \
                ms.container AS file_container, \
                CASE ms.protocol WHEN 'file' THEN 'local' WHEN 'strm' THEN 'strm' \
                                 ELSE ms.protocol END AS path_type, \
                COALESCE(ms.path, ms.remote_path) AS path_url, \
                ms.metadata AS file_metadata, ms.chapters AS file_chapters, \
                ms.item_id, ms.id AS media_id \
         FROM media_source ms \
         WHERE ms.item_id = ? \
         ORDER BY ms.id",
    )
    .bind(item_id)
    .fetch_all(db.pool())
    .await
    .context("list_media_sources")?;
    Ok(rows)
}

/// 播放取流所需的媒体源最小行：按 uuid 定位，供本地 Range 与直链分派共用。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlaybackSourceRow {
    /// 统一后的播放地址：`COALESCE(path, remote_path)`。
    pub path_url: Option<String>,
    /// 归一化后的路径类型：file→local、strm→strm，其余保留原 protocol；NULL 表示普通 http 直链。
    pub path_type: Option<String>,
}

/// 按 uuid 查询取流所需的媒体源（只取首行，与旧取流入口一致）。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn find_playback_source(db: &Db, uuid: &str) -> Result<Option<PlaybackSourceRow>> {
    sqlx::query_as::<_, PlaybackSourceRow>(
        "SELECT COALESCE(path, remote_path) AS path_url, \
                CASE protocol WHEN 'file' THEN 'local' WHEN 'strm' THEN 'strm' ELSE protocol END AS path_type \
         FROM media_source \
         WHERE uuid = ? LIMIT 1",
    )
    .bind(uuid)
    .fetch_optional(db.pool())
    .await
    .context("按 uuid 查询播放媒体源")
}

/// 按 uuid 查询媒体源自增 id（字幕端点按内部序号定位时使用）。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn find_media_source_id(db: &Db, uuid: &str) -> Result<Option<i64>> {
    sqlx::query_scalar::<_, i64>("SELECT id FROM media_source WHERE uuid = ? LIMIT 1")
        .bind(uuid)
        .fetch_optional(db.pool())
        .await
        .context("按 uuid 查询媒体源 id")
}

/// 按媒体源 id 与 0 基内部序号查询外挂字幕的本地文件路径。
///
/// 行按 `id` 升序偏移，与 DTO 的 `DeliveryUrl` `/Videos/{uuid}/Subtitles/{i}`
/// 使用同一序号。
///
/// # Errors
///
/// 数据库查询失败或路径列无法解码时返回错误。
pub async fn get_subtitle_path(db: &Db, media_id: i64, index: i64) -> Result<Option<String>> {
    sqlx::query_scalar::<_, String>(
        "SELECT path FROM external_subtitle \
         WHERE media_source_id = ? ORDER BY id LIMIT 1 OFFSET ?",
    )
    .bind(media_id)
    .bind(index.max(0))
    .fetch_optional(db.pool())
    .await
    .context("查询外部字幕路径")
}

/// `external_subtitle` 行：按来源归属，供 DTO 组装该源的外部字幕流。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ExternalSubtitleRow {
    /// 所属 `media_source` 自增 id；批量结果按它稳定索引。
    pub media_source_id: i64,
    /// 字幕文件名（原始显示标题）。
    pub display_title: Option<String>,
    /// 字幕编码名（如 subrip/ass）。
    pub codec: Option<String>,
    /// 本地字幕文件路径。
    pub path: Option<String>,
    /// 是否强制字幕，以 0/1 整数承载（sqlx Any 下 bool 解码失败）。
    pub is_forced: i64,
}

/// 一次批取多个媒体源的外挂字幕，返回 `media_source_id → 字幕行（按 id 升序）`。
///
/// 空输入直接返回空表；来源较多时按固定页大小分块查询，避免绑定参数超过
/// SQLite 等驱动的上限。同一来源的全部字幕总在同一块内，组内顺序即全局 `id` 顺序。
///
/// # Errors
///
/// 任一分块数据库查询失败时返回错误。
pub async fn list_external_subtitles(
    db: &Db,
    media_source_ids: &[i64],
) -> Result<HashMap<i64, Vec<ExternalSubtitleRow>>> {
    // 单次 `IN (...)` 的来源个数上限，远低于 SQLite 的绑定参数上限。
    const BATCH: usize = 400;
    let mut ids = media_source_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut grouped: HashMap<i64, Vec<ExternalSubtitleRow>> = HashMap::new();
    for chunk in ids.chunks(BATCH) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT media_source_id, display_title, codec, path, is_forced \
             FROM external_subtitle WHERE media_source_id IN ({placeholders}) ORDER BY id"
        );
        let mut q = sqlx::query_as::<_, ExternalSubtitleRow>(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        let rows = q
            .fetch_all(db.pool())
            .await
            .context("批量查询外部字幕失败")?;
        for row in rows {
            grouped.entry(row.media_source_id).or_default().push(row);
        }
    }
    Ok(grouped)
}

// ---------------------------------------------------------------------------
// 媒体探测：待探测队列、写入前快照与带条件的结果落库。
// ---------------------------------------------------------------------------

/// 探测前读取的媒体源快照，用于隔离长时 I/O 期间发生的重扫、换源或并发写入。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProbeSourceSnapshot {
    pub id: i64,
    pub item_id: i64,
    pub uuid: String,
    pub status: String,
    pub protocol: String,
    pub path: Option<String>,
    pub remote_path: Option<String>,
    pub origin_path: Option<String>,
    pub origin_mtime_ns: Option<i64>,
    pub origin_size: Option<i64>,
    pub metadata: Option<String>,
    pub chapters: Option<String>,
    pub file_size: Option<i64>,
    pub file_duration: Option<i64>,
    pub container: Option<String>,
    pub updated_at: String,
}

/// 固定构造或真实探测得到的写入载荷；失败/空值不会抹掉已有的有效历史信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeWrite {
    /// ffprobe 是否正常成功；失败时只可补入缺失的原生时长并结束 pending。
    pub success: bool,
    /// 非空流列表的 JSON；空或非法值不覆盖旧流。
    pub metadata: Option<String>,
    /// 非空章节列表的 JSON；空或非法值不覆盖旧章节。
    pub chapters: Option<String>,
    /// 成功时的有效时长；失败时仅作为原生头部时长补入旧值为空的源。
    pub file_duration: Option<i64>,
    pub file_size: Option<i64>,
    pub container: Option<String>,
}

/// 探测写入策略：后台/回填只补缺失；手动 force 可用非空新值刷新对应旧值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    /// 自动队列与播放回填：只补缺失字段，不覆盖已有有效结果。
    FillMissing,
    /// 手动强制探测：成功后可用非空新值覆盖对应旧值；失败/空值仍保留历史。
    Force,
}

/// 条件落库结果：写入、无需改写（历史结果更好或相同），或快照已过期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeWriteOutcome {
    Updated,
    Unchanged,
    Superseded,
}

/// 读取探测前的身份、目标、来源指纹及当前结果版本。
///
/// # Errors
///
/// 数据库读取失败时返回错误。
pub async fn get_probe_snapshot(db: &Db, source_id: i64) -> Result<Option<ProbeSourceSnapshot>> {
    let marker = probe_param(db, 1);
    let sql = format!(
        "SELECT id, item_id, uuid, status, protocol, path, remote_path, origin_path, \
         origin_mtime_ns, origin_size, metadata, chapters, file_size, file_duration, container, \
         updated_at FROM media_source WHERE id = {marker}"
    );
    sqlx::query_as::<_, ProbeSourceSnapshot>(&sql)
        .bind(source_id)
        .fetch_optional(db.pool())
        .await
        .context("读取探测源快照失败")
}

/// 以快照作乐观并发条件写入探测结果。
///
/// [`ProbeMode::FillMissing`] 只补缺失字段；[`ProbeMode::Force`] 成功且新值非空时刷新
/// 对应旧字段。两种模式遇到失败或空值都保留有效历史；失败可单独补入正的原生时长。
/// 失败的 pending 源必落 `failed` 终态，避免带旧结果的行永久重试。
/// WHERE 同时核对 id/uuid/item_id、状态、协议、互斥目标、origin 指纹和 updated_at；
/// 任一字段变化即拒绝旧结果。全部更新在单条 SQL 中完成，不在事务中等待网络。
///
/// # Errors
///
/// UPDATE 执行失败时返回错误，不吞写入错误。
pub async fn save_probe_result(
    db: &Db,
    snapshot: &ProbeSourceSnapshot,
    write: &ProbeWrite,
    mode: ProbeMode,
) -> Result<ProbeWriteOutcome> {
    let mut next = snapshot.clone();
    if write.success {
        let force = mode == ProbeMode::Force;
        if has_nonempty_json_array(write.metadata.as_deref())
            && (force || !has_nonempty_json_array(next.metadata.as_deref()))
        {
            next.metadata.clone_from(&write.metadata);
        }
        if has_nonempty_json_array(write.chapters.as_deref())
            && (force || !has_nonempty_json_array(next.chapters.as_deref()))
        {
            next.chapters.clone_from(&write.chapters);
        }
        if let Some(duration) = write.file_duration.filter(|v| *v > 0)
            && (force || !next.file_duration.is_some_and(|v| v > 0))
        {
            next.file_duration = Some(duration);
        }
        if let Some(size) = write.file_size.filter(|v| *v > 0)
            && (force || !next.file_size.is_some_and(|v| v > 0))
        {
            next.file_size = Some(size);
        }
        if let Some(container) = write.container.as_deref().filter(|v| !v.is_empty())
            && (force || !next.container.as_deref().is_some_and(|v| !v.is_empty()))
        {
            next.container = Some(container.to_string());
        }
        next.status = "ok".to_string();
    } else {
        if !next.file_duration.is_some_and(|v| v > 0)
            && let Some(duration) = write.file_duration.filter(|v| *v > 0)
        {
            next.file_duration = Some(duration);
        }
        if snapshot.status == "pending" || !has_usable_history(snapshot) {
            next.status = "failed".to_string();
        }
    }

    if next.status == snapshot.status
        && next.container == snapshot.container
        && next.file_size == snapshot.file_size
        && next.file_duration == snapshot.file_duration
        && next.metadata == snapshot.metadata
        && next.chapters == snapshot.chapters
    {
        let current = get_probe_snapshot(db, snapshot.id).await?;
        return Ok(
            if current
                .as_ref()
                .is_some_and(|cur| probe_snapshot_matches(cur, snapshot))
            {
                ProbeWriteOutcome::Unchanged
            } else {
                ProbeWriteOutcome::Superseded
            },
        );
    }

    let sql = format!(
        "UPDATE media_source SET status = {}, container = {}, file_size = {}, file_duration = {}, \
         metadata = {}, chapters = {}, updated_at = {} \
         WHERE id = {} AND uuid = {} AND item_id = {} AND status = {} AND protocol = {} \
           AND {} AND {} AND {} AND {} AND {} AND updated_at = {}",
        probe_param(db, 1),
        probe_param(db, 2),
        probe_param(db, 3),
        probe_param(db, 4),
        probe_json_param(db, 5),
        probe_json_param(db, 6),
        probe_param(db, 7),
        probe_param(db, 8),
        probe_param(db, 9),
        probe_param(db, 10),
        probe_param(db, 11),
        probe_param(db, 12),
        probe_nullable_eq(db, "path", 13),
        probe_nullable_eq(db, "remote_path", 14),
        probe_nullable_eq(db, "origin_path", 15),
        probe_nullable_eq(db, "origin_mtime_ns", 16),
        probe_nullable_eq(db, "origin_size", 17),
        probe_param(db, 18),
    );
    let now = emrs_core::emby::format_time_now();
    let changed = sqlx::query(&sql)
        .bind(&next.status)
        .bind(next.container.as_deref())
        .bind(next.file_size)
        .bind(next.file_duration)
        .bind(next.metadata.as_deref())
        .bind(next.chapters.as_deref())
        .bind(&now)
        .bind(snapshot.id)
        .bind(&snapshot.uuid)
        .bind(snapshot.item_id)
        .bind(&snapshot.status)
        .bind(&snapshot.protocol)
        .bind(snapshot.path.as_deref())
        .bind(snapshot.remote_path.as_deref())
        .bind(snapshot.origin_path.as_deref())
        .bind(snapshot.origin_mtime_ns)
        .bind(snapshot.origin_size)
        .bind(&snapshot.updated_at)
        .execute(db.pool())
        .await
        .with_context(|| format!("保存媒体源 {} 的探测结果失败", snapshot.id))?;
    Ok(if changed.rows_affected() == 1 {
        ProbeWriteOutcome::Updated
    } else {
        ProbeWriteOutcome::Superseded
    })
}

/// 手动探测候选源 id：默认只取缺流信息/时长的本地源，force 取全部本地源。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn list_probe_source_ids(db: &Db, force: bool) -> Result<Vec<i64>> {
    let sql = if force {
        "SELECT id FROM media_source WHERE protocol = 'file' ORDER BY id".to_string()
    } else {
        let missing = match db.dialect() {
            Dialect::Sqlite => {
                "metadata IS NULL OR TRIM(metadata) = '' OR TRIM(metadata) = '[]' \
                 OR TRIM(metadata) = 'null'"
            }
            Dialect::Postgres => {
                "metadata IS NULL OR metadata = '[]'::jsonb OR metadata = 'null'::jsonb"
            }
            Dialect::Mysql => "metadata IS NULL OR CAST(metadata AS CHAR) IN ('', '[]', 'null')",
        };
        format!(
            "SELECT id FROM media_source WHERE protocol = 'file' \
             AND ({missing} OR file_duration IS NULL) ORDER BY id"
        )
    };
    sqlx::query_scalar::<_, i64>(&sql)
        .fetch_all(db.pool())
        .await
        .context("查询手动探测媒体源失败")
}

/// 生成 SQL 参数占位符：PostgreSQL 用 `$n`，SQLite/MySQL 用 `?`。
fn probe_param(db: &Db, index: usize) -> String {
    if db.dialect() == Dialect::Postgres {
        format!("${index}")
    } else {
        "?".to_string()
    }
}

/// 生成 JSON 列参数表达式；PostgreSQL 显式转为 JSONB，兼容 Any 驱动的文本绑定。
fn probe_json_param(db: &Db, index: usize) -> String {
    let marker = probe_param(db, index);
    if db.dialect() == Dialect::Postgres {
        format!("CAST({marker} AS JSONB)")
    } else {
        marker
    }
}

/// 生成三方言的 NULL 安全相等条件，供目标与来源指纹快照比较。
fn probe_nullable_eq(db: &Db, column: &str, index: usize) -> String {
    let marker = probe_param(db, index);
    match db.dialect() {
        Dialect::Sqlite => format!("{column} IS {marker}"),
        Dialect::Postgres => format!("{column} IS NOT DISTINCT FROM {marker}"),
        Dialect::Mysql => format!("{column} <=> {marker}"),
    }
}

/// 判断序列化结果是否非空 JSON 数组（空数组、null 或损坏内容都视为无新信息）。
fn has_nonempty_json_array(value: Option<&str>) -> bool {
    value
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|v| v.as_array().map(|items| !items.is_empty()))
        .unwrap_or(false)
}

/// 判断快照是否已有可用的探测历史（非空流/章节或有效时长）。
fn has_usable_history(snapshot: &ProbeSourceSnapshot) -> bool {
    has_nonempty_json_array(snapshot.metadata.as_deref())
        || has_nonempty_json_array(snapshot.chapters.as_deref())
        || snapshot.file_duration.is_some_and(|duration| duration > 0)
}

/// 核对两条快照的身份、状态、目标、origin 指纹、结果版本与已有可写字段是否一致。
fn probe_snapshot_matches(left: &ProbeSourceSnapshot, right: &ProbeSourceSnapshot) -> bool {
    left.id == right.id
        && left.item_id == right.item_id
        && left.uuid == right.uuid
        && left.status == right.status
        && left.protocol == right.protocol
        && left.path == right.path
        && left.remote_path == right.remote_path
        && left.origin_path == right.origin_path
        && left.origin_mtime_ns == right.origin_mtime_ns
        && left.origin_size == right.origin_size
        && left.container == right.container
        && left.file_size == right.file_size
        && left.file_duration == right.file_duration
        && left.metadata == right.metadata
        && left.chapters == right.chapters
        && left.updated_at == right.updated_at
}

/// 待探测本地源 id 队列；仅 `status='pending' AND protocol='file'`，按 id 稳定排序。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn list_pending_file_source_ids(db: &Db, batch: i64) -> Result<Vec<i64>> {
    let marker = probe_param(db, 1);
    let sql = format!(
        "SELECT id FROM media_source \
         WHERE status = 'pending' AND protocol = 'file' ORDER BY id LIMIT {marker}"
    );
    sqlx::query_scalar::<_, i64>(&sql)
        .bind(batch)
        .fetch_all(db.pool())
        .await
        .context("查询待探测本地源失败")
}

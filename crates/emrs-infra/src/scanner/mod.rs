//! 目录扫描 + 数据库写入。
//!
//! 遍历库目录，识别 STRM 文件，按目录结构创建 `item`（movie/series/season/
//! episode 自引用树）/ `media_source` / `item_image` 记录，幂等 upsert。
//! 内嵌流信息存 `media_source.metadata` JSON；`external_subtitle` 只存外部字幕
//! （外挂附件）。库路径挂 `library` + `library_path`。
//!
//! 元数据分离约定：扫描只落物理事实——**不触网、不跑 ffprobe**。TMDB 刮削由
//! Scrape 阶段消费 `item.scrape_status='pending'` 完成；流信息由 Probe 阶段
//! 消费 `media_source.status='pending'`（file 协议）完成。外挂字幕关联依赖
//! 目录列举与文件名匹配，留在扫描期执行，与 ffprobe 无耦合。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use emrs_core::playback::local_file_path;
use tracing::info;

use crate::db::Db;
use crate::http_client::Outbound;

use crate::filename;
use crate::nfo;
use crate::probe;
use crate::stores::StreamInfo;
use crate::stores::image_store;
use crate::stores::insert;
use crate::stores::media_store;
use crate::stores::scan_source_store;
use crate::stores::scrape_store;
use crate::strm::parse_strm;
mod scrape;

/// 扫描结果统计。
#[derive(Debug, Default)]
pub struct ScanStats {
    pub libraries: usize,
    pub movies: usize,
    pub series: usize,
    pub episodes: usize,
    pub media: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// 批量元数据刮削（TMDB）统计。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScrapeStats {
    /// 成功刮削（写入了 tmdb_id 及元数据）。
    pub scraped: usize,
    /// 跳过（已有 tmdb_id 且非 force，或未配置 TMDB key）。
    pub skipped: usize,
    /// 匹配不到（终态 none；保留基础信息）。
    pub none: usize,
    /// 失败（TMDB 请求异常：重试中或达上限转 failed）。
    pub failed: usize,
    /// 刮削期间条目被重新指定/改写，过期结果已丢弃（不写状态、不计重试）。
    pub superseded: usize,
}

/// 单条刮削结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeOutcome {
    Scraped,
    Skipped,
    NotFound,
    Failed,
    /// 刮削期间条目已被重新指定/改写，带守卫的落库被拒绝，旧结果已丢弃。
    Superseded,
}

/// 媒体文件元数据（本地直扫时填充；STRM 走默认空值）。
#[derive(Debug, Clone, Default)]
pub struct MediaMeta {
    pub file_size: Option<i64>,
    pub file_second: Option<i64>,
    pub container: Option<String>,
    /// ffprobe 解析的流信息（序列化到 `media_source.metadata`）。
    pub streams: Vec<StreamInfo>,
    /// ffprobe 解析的章节（Emby `ChapterInfo` 形状，序列化到 `media_source.chapters`）。
    pub chapters: Vec<serde_json::Value>,
}

/// 一次统一媒体探测的可观察结果，供自动、手动与播放回填分别计数或记日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// 探测成功且条件 UPDATE 写入了新结果。
    Updated,
    /// 探测成功但现有结果无需改写（或历史结果更完整）。
    Unchanged,
    /// 快照已过期或源不再是待探测状态，旧结果被拒绝。
    Superseded,
    /// ffprobe 执行/解析失败（无历史结果时已记为 failed）。
    Failed,
    /// 本地目标缺失/不是常规文件（无历史结果时已记为 failed）。
    Missing,
}

/// 目录扫描器。
pub struct Scanner {
    db: Arc<Db>,
    /// TMDB API key（空字符串表示不刮削）。
    tmdb_api_key: String,
    /// 出网配置（代理 + hosts 覆盖，TMDB 刮削用）。
    outbound: Arc<Outbound>,
    /// TMDB 进程级限速（次/秒），透传给内部构造的 TmdbConfig。
    /// 默认 20；流水线消费路径用 pipeline.scrape_rate_limit_per_sec 覆盖。
    tmdb_rate_limit_per_sec: u32,
    /// 扫描写库节流：每处理 N 个文件让出一次写锁（0 关闭）。见 `scan_path`。
    yield_every_files: usize,
    /// 每让出一次的休眠毫秒。
    yield_ms: u64,
    /// 本次 scan 已处理文件计数（scan_path 进入时清零，写锁外无并发）。
    file_counter: std::sync::atomic::AtomicUsize,
    /// 复用的 TMDB 客户端：首次刮削时按 key/出网/限速构造一次，同一批条目共享连接池。
    tmdb: std::sync::OnceLock<crate::tmdb::TmdbScraper>,
}

/// 全局扫描互斥：scan job 与 watch 触发的扫描可能并发，
/// SELECT-then-INSERT 式 upsert 在并发下会产生重复行，必须串行化。
static SCAN_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Scanner {
    /// 创建扫描器（无代理、无 hosts）。
    ///
    /// `tmdb_api_key` 为空时跳过 TMDB 刮削。
    pub fn new(db: Arc<Db>, tmdb_api_key: String) -> Self {
        Self::with_rate(db, tmdb_api_key, Outbound::none(), 20)
    }

    /// 创建扫描器并指定出网配置（代理 / hosts）。
    pub fn with_outbound(db: Arc<Db>, tmdb_api_key: String, outbound: Arc<Outbound>) -> Self {
        Self::with_rate(db, tmdb_api_key, outbound, 20)
    }

    /// 创建扫描器并指定出网配置与进程级限速（次/秒，0 不限速）。
    pub fn with_rate(
        db: Arc<Db>,
        tmdb_api_key: String,
        outbound: Arc<Outbound>,
        rate_limit_per_sec: u32,
    ) -> Self {
        Self {
            db,
            tmdb_api_key,
            outbound,
            tmdb_rate_limit_per_sec: rate_limit_per_sec,
            yield_every_files: 0,
            yield_ms: 0,
            file_counter: std::sync::atomic::AtomicUsize::new(0),
            tmdb: std::sync::OnceLock::new(),
        }
    }

    /// 设置扫描写库节流：每处理 `every` 个文件休眠 `ms` 毫秒让出写锁（0 关闭）。
    pub fn with_yield(mut self, every: usize, ms: u64) -> Self {
        self.yield_every_files = every;
        self.yield_ms = ms;
        self
    }

    /// 内部构造 TmdbConfig 的统一入口（key / 出网 / 限速三处收敛）。
    pub(super) fn tmdb_config(&self) -> crate::tmdb::TmdbConfig {
        crate::tmdb::TmdbConfig {
            api_key: self.tmdb_api_key.clone(),
            outbound: self.outbound.clone(),
            requests_per_second: self.tmdb_rate_limit_per_sec,
            ..Default::default()
        }
    }

    /// 取本 Scanner 复用的 TMDB 刮削客户端；首次调用时按 [`Self::tmdb_config`] 构造。
    pub(super) fn tmdb_scraper(&self) -> &crate::tmdb::TmdbScraper {
        self.tmdb
            .get_or_init(|| crate::tmdb::TmdbScraper::new(self.tmdb_config()))
    }

    /// 扫描指定路径，创建/更新库记录并扫描媒体文件。
    pub async fn scan_path(&self, path: &Path) -> Result<ScanStats> {
        // 互斥：同一时刻只允许一个扫描（跨 scan job / watch / CLI import）
        let _guard = SCAN_MUTEX.lock().await;
        // 重置本次扫描的写节流计数（scan_path 持 SCAN_MUTEX，无并发写计数竞争）。
        self.file_counter
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let canonical = std::fs::canonicalize(path)
            .with_context(|| format!("无法解析路径: {}", path.display()))?;
        let path_str = normalize_canonical_path(&canonical);

        // 1. 创建或获取 library + library_path 记录
        let library_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Library".to_string());

        let library_id = self.upsert_library(&library_name, &path_str).await?;
        let mut stats = ScanStats {
            libraries: 1,
            ..Default::default()
        };

        // 2. 递归扫描目录
        self.scan_dir(&canonical, library_id, &mut stats).await?;

        Ok(stats)
    }

    /// 探测一条仍处于 pending 的自动队列源；开始时已不是 pending 则不再启动探测。
    ///
    /// # Errors
    ///
    /// 快照读取或条件写入失败时返回错误。
    pub async fn probe_pending_media_source(
        &self,
        media_source_id: i64,
        timeout: Duration,
    ) -> Result<ProbeOutcome> {
        self.probe_media_source_mode(
            media_source_id,
            timeout,
            true,
            media_store::ProbeMode::FillMissing,
        )
        .await
    }

    /// 后台手动回填/播放回填入口：使用只补缺失策略，在传真实超时内探测并条件落库。
    ///
    /// # Errors
    ///
    /// 快照读取或条件写入失败时返回错误；ffprobe 失败以 [`ProbeOutcome::Failed`] 返回。
    pub async fn probe_media_source_with_timeout(
        &self,
        media_source_id: i64,
        timeout: Duration,
    ) -> Result<ProbeOutcome> {
        self.probe_media_source_mode(
            media_source_id,
            timeout,
            false,
            media_store::ProbeMode::FillMissing,
        )
        .await
    }

    /// 手动 force 入口：成功且非空的新值可刷新已有字段，失败/空值仍保留历史。
    ///
    /// # Errors
    ///
    /// 快照读取或条件写入失败时返回错误；ffprobe 失败以 [`ProbeOutcome::Failed`] 返回。
    pub async fn probe_media_source_force(
        &self,
        media_source_id: i64,
        timeout: Duration,
    ) -> Result<ProbeOutcome> {
        self.probe_media_source_mode(
            media_source_id,
            timeout,
            false,
            media_store::ProbeMode::Force,
        )
        .await
    }

    /// 统一探测流程：I/O 前读目标与 origin 指纹快照，I/O 后仅按该版本条件落库。
    ///
    /// 本地 file 源先做原生头部时长解析，ffprobe 缺失时由 `format.duration` 兜底；
    /// 远端直链不读本地文件，直接探测 URL。落库全部交由 media_store，换源或并发
    /// 新结果使快照失效时不会写入旧结果；待探测失败会终结 pending，避免无限重试。
    ///
    /// # Errors
    ///
    /// 快照读取、失败状态落库或成功结果写入返回数据库错误。
    async fn probe_media_source_mode(
        &self,
        media_source_id: i64,
        timeout: Duration,
        pending_only: bool,
        mode: media_store::ProbeMode,
    ) -> Result<ProbeOutcome> {
        let Some(snapshot) = media_store::get_probe_snapshot(&self.db, media_source_id).await?
        else {
            return Ok(ProbeOutcome::Superseded);
        };
        if pending_only && snapshot.status != "pending" {
            return Ok(ProbeOutcome::Superseded);
        }

        let Some(raw_target) = snapshot
            .path
            .as_deref()
            .or(snapshot.remote_path.as_deref())
            .filter(|value| !value.is_empty())
        else {
            self.save_failed_probe(&snapshot, "媒体源缺少探测目标", mode)
                .await?;
            return Ok(ProbeOutcome::Failed);
        };
        let is_local = snapshot.protocol == "file";
        let target = if is_local {
            PathBuf::from(local_file_path(raw_target).as_ref())
        } else {
            PathBuf::from(raw_target)
        };

        let native_second = if is_local {
            match tokio::fs::metadata(&target).await {
                Ok(meta) if meta.is_file() => probe::probe_duration(&target).await,
                _ => {
                    self.save_failed_probe(&snapshot, "本地目标缺失或不是常规文件", mode)
                        .await?;
                    return Ok(ProbeOutcome::Missing);
                }
            }
        } else {
            None
        };
        let container = target
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(probe::container_for)
            .map(str::to_string);
        let (media, probe_ok, reason) =
            match probe::probe_media_checked_with_timeout(&target, timeout).await {
                Ok(media) => (media, true, None),
                Err(reason) => (probe::ProbeMedia::default(), false, Some(reason)),
            };
        let file_second = native_second.or(media.format_duration);
        tracing::debug!(
            media_source_id,
            file_second,
            native_second,
            ffprobe_second = media.format_duration,
            "时长回填"
        );
        let streams_json = (probe_ok && !media.streams.is_empty())
            .then(|| serde_json::to_string(&media.streams).unwrap_or_else(|_| "[]".to_string()));
        let chapters_json = (probe_ok && !media.chapters.is_empty())
            .then(|| serde_json::to_string(&media.chapters).unwrap_or_else(|_| "[]".to_string()));
        let write = media_store::ProbeWrite {
            success: probe_ok,
            metadata: streams_json,
            chapters: chapters_json,
            file_duration: file_second,
            file_size: media.format_size,
            container,
        };
        let saved = media_store::save_probe_result(&self.db, &snapshot, &write, mode).await?;
        tracing::info!(
            media_source_id,
            probe_ok,
            outcome = ?saved,
            reason = reason.as_deref().unwrap_or(""),
            "probe 完成"
        );
        Ok(if !probe_ok {
            ProbeOutcome::Failed
        } else {
            match saved {
                media_store::ProbeWriteOutcome::Updated => ProbeOutcome::Updated,
                media_store::ProbeWriteOutcome::Unchanged => ProbeOutcome::Unchanged,
                media_store::ProbeWriteOutcome::Superseded => ProbeOutcome::Superseded,
            }
        })
    }

    /// 把无法开始的探测按模式落库（pending 终结、无历史则 failed），并传播写入错误。
    ///
    /// # Errors
    ///
    /// 条件写入失败时返回错误。
    async fn save_failed_probe(
        &self,
        snapshot: &media_store::ProbeSourceSnapshot,
        reason: &str,
        mode: media_store::ProbeMode,
    ) -> Result<()> {
        tracing::warn!(media_source_id = snapshot.id, reason, "probe 无法开始");
        media_store::save_probe_result(
            &self.db,
            snapshot,
            &media_store::ProbeWrite::default(),
            mode,
        )
        .await?;
        Ok(())
    }

    /// 递归扫描目录。
    async fn scan_dir(&self, dir: &Path, library_id: i64, stats: &mut ScanStats) -> Result<()> {
        let mut entries = match tokio::fs::read_dir(dir).await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "无法读取目录");
                stats.errors += 1;
                return Ok(());
            }
        };

        // 收集子目录、strm 文件、视频源文件、nfo 文件、字幕文件
        let mut subdirs = Vec::new();
        let mut strm_files = Vec::new();
        let mut video_files = Vec::new();
        let mut nfo_files = Vec::new();
        let mut subtitle_files = Vec::new();

        while let Some(entry) = entries.next_entry().await? {
            let ft = entry.file_type().await?;
            let path = entry.path();
            if ft.is_dir() {
                subdirs.push(path);
            } else if ft.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext == "strm" {
                    strm_files.push(path);
                } else if ext == "nfo" {
                    nfo_files.push(path);
                } else if ext == "srt" || ext == "ass" || ext == "ssa" || ext == "vtt" {
                    subtitle_files.push(path);
                } else if probe::is_video_ext(&ext) {
                    video_files.push(path);
                }
            }
        }

        // 先处理 STRM；同目录同名（同 stem）时 STRM 优先，视频源跳过避免重复媒体
        if !strm_files.is_empty() {
            for strm_path in &strm_files {
                if let Err(e) = self
                    .process_strm(strm_path, library_id, &nfo_files, &subtitle_files, stats)
                    .await
                {
                    tracing::warn!(path = %strm_path.display(), error = %e, "处理 STRM 失败");
                    stats.errors += 1;
                }
            }
        }

        if !video_files.is_empty() {
            let strm_stems: HashSet<String> = strm_files
                .iter()
                .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
                .collect();
            for video_path in &video_files {
                let stem = video_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if !stem.is_empty() && strm_stems.contains(stem) {
                    continue;
                }
                if let Err(e) = self
                    .process_video_file(video_path, library_id, &nfo_files, &subtitle_files, stats)
                    .await
                {
                    tracing::warn!(path = %video_path.display(), error = %e, "处理视频源失败");
                    stats.errors += 1;
                }
            }
        }

        // 递归子目录
        for subdir in subdirs {
            Box::pin(self.scan_dir(&subdir, library_id, stats)).await?;
        }

        Ok(())
    }

    /// 处理单个 STRM 文件（Movie 或 Series Episode）。
    async fn process_strm(
        &self,
        strm_path: &Path,
        library_id: i64,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        let content = tokio::fs::read(strm_path)
            .await
            .with_context(|| format!("读取 STRM 失败: {}", strm_path.display()))?;

        let strm_dir = strm_path.parent().unwrap();
        let parsed = parse_strm(&content, strm_dir)?;

        // 文件名（不含扩展名）解析一次，分类与后续识别共用，避免反复拆扩展名。
        let file_stem = strm_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        let display_name = file_stem.trim_end_matches(".strm").to_string();
        let pn = filename::parse_filename(&display_name);
        // 来源是实际扫描到的 .strm 文件；播放目标是其内容解析出的路径/URL。
        let origin = source_origin(strm_path).await?;

        if is_episode_media(strm_path, &pn) {
            self.process_episode(
                strm_path,
                library_id,
                &display_name,
                &pn,
                &origin,
                &parsed,
                &MediaMeta::default(),
                nfo_files,
                subtitle_files,
                stats,
            )
            .await?;
        } else {
            self.process_movie(
                strm_path,
                library_id,
                &display_name,
                &pn,
                &origin,
                &parsed,
                &MediaMeta::default(),
                nfo_files,
                subtitle_files,
                stats,
            )
            .await?;
        }

        Ok(())
    }

    /// 处理本地视频源文件（直接入库，path_type='local'，带大小/时长/容器元数据）。
    async fn process_video_file(
        &self,
        video_path: &Path,
        library_id: i64,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        // 来源 = 实际视频文件本身（规范路径 + 指纹）；播放目标 path 与来源路径相同。
        let origin = source_origin(video_path).await?;
        let container = video_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .and_then(|e| probe::container_for(&e))
            .map(String::from);
        let parsed = crate::strm::StrmPath {
            path_type: "local".to_string(),
            path_url: origin.path.clone(),
        };
        let meta = MediaMeta {
            file_size: origin.size,
            container,
            ..Default::default()
        };
        let file_stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        let display_name = file_stem.trim_end_matches(".strm").to_string();
        let pn = filename::parse_filename(&display_name);

        if is_episode_media(video_path, &pn) {
            self.process_episode(
                video_path,
                library_id,
                &display_name,
                &pn,
                &origin,
                &parsed,
                &meta,
                nfo_files,
                subtitle_files,
                stats,
            )
            .await?;
        } else {
            self.process_movie(
                video_path,
                library_id,
                &display_name,
                &pn,
                &origin,
                &parsed,
                &meta,
                nfo_files,
                subtitle_files,
                stats,
            )
            .await?;
        }
        Ok(())
    }

    /// 处理电影（本地视频或 STRM）：来源优先、同库 provider、同目录片名+年份依次复用。
    #[allow(clippy::too_many_arguments)]
    async fn process_movie(
        &self,
        strm_path: &Path,
        library_id: i64,
        title: &str,
        pn: &filename::ParsedName,
        origin: &scan_source_store::SourceOrigin,
        parsed: &crate::strm::StrmPath,
        meta: &MediaMeta,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();

        // 查找同 stem NFO
        let stem = strm_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let nfo = nfo_files
            .iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(stem))
            .and_then(|p| nfo::read_nfo(p));

        // 决定标题：NFO 标题 > 文件名（已去 provider 标签）
        let raw_title = nfo
            .as_ref()
            .and_then(|n| n.title.as_deref())
            .unwrap_or(&pn.title);
        let final_title = if raw_title.is_empty() {
            title.to_string()
        } else {
            raw_title.to_string()
        };
        // 识别键：NFO 优先，其次文件名 provider 与年份。
        let identity = scan_source_store::MovieIdentity {
            title: final_title.clone(),
            year: nfo.as_ref().and_then(|n| n.year).or(pn.year),
            tmdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.tmdb_id.as_deref()),
                pn.tmdb_id.as_deref(),
            ),
            imdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.imdb_id.as_deref()),
                pn.imdb_id.as_deref(),
            ),
            tvdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.tvdb_id.as_deref()),
                pn.tvdb_id.as_deref(),
            ),
        };

        // 复用顺序：本库来源 origin_path（含旧目标回退）→ 同库有效 provider → 同目录片名+年份。
        let matched = self
            .find_existing_source(library_id, origin, parsed)
            .await?;
        let origin_dir = origin
            .path
            .rsplit_once('/')
            .map_or(origin.path.as_str(), |(dir, _)| dir);
        let item_id = match matched.as_ref() {
            Some(src) => src.item_id,
            None => {
                match scan_source_store::find_movie_by_provider(&self.db, library_id, &identity)
                    .await?
                {
                    Some(id) => id,
                    None => match scan_source_store::find_movie_by_dir_title_year(
                        &self.db, library_id, origin_dir, pn, &identity,
                    )
                    .await?
                    {
                        Some(id) => id,
                        None => {
                            scan_source_store::insert_movie(&self.db, library_id, &identity, &now)
                                .await?
                        }
                    },
                }
            }
        };
        // 只补缺失的 provider/年份；不覆盖已有 NFO/刮削值。
        scan_source_store::fill_movie_identity(&self.db, item_id, &identity).await?;

        // NFO 元数据优先写入（高于 TMDB 刮削结果；NFO 已有的 id 不再覆盖）
        if let Some(ref nfo) = nfo {
            self.update_item_meta(
                item_id,
                &final_title,
                nfo.description.as_deref(),
                nfo.air_date.as_deref(),
                nfo.year,
                nfo.tmdb_id.as_deref(),
                nfo.imdb_id.as_deref(),
                nfo.tvdb_id.as_deref(),
                nfo.runtime,
                nfo.tagline.as_deref(),
                nfo.status.as_deref(),
                nfo.official_rating.as_deref(),
                nfo.community_rating,
            )
            .await;
        }

        // 落 media_source：同源保留或原地刷新，新版本/新来源追加，绝不按 item_id 删除旧源。
        let name = strm_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let (media_source_id, reused) = self
            .save_source(item_id, name, parsed, origin, meta, &now, matched)
            .await?;

        // 外挂附件：字幕（内嵌流已存 media_source.metadata，不再写 external_subtitle）。
        // 复用/新插都跑——attach 幂等，补齐新增的外挂字幕文件。
        self.attach_subtitles_by_stem(media_source_id, stem, subtitle_files)
            .await;

        // NFO 富元数据兜底：分类/制片/标签/演员/海报/背景（幂等，重扫不 churn）。
        if let Some(ref nfo) = nfo {
            self.apply_nfo_relations(item_id, nfo).await;
        }

        if reused {
            info!(title = %final_title, "跳过重复电影源（保留既有 media_source）");
            stats.skipped += 1;
        } else {
            info!(title = %final_title, media_source_id, "导入电影");
            stats.movies += 1;
            stats.media += 1;
        }
        self.throttle_scan_write().await;
        Ok(())
    }

    /// 处理剧集类型 STRM（Series → Season → Episode → Media）。
    #[allow(clippy::too_many_arguments)]
    async fn process_episode(
        &self,
        strm_path: &Path,
        library_id: i64,
        title: &str,
        pn: &filename::ParsedName,
        origin: &scan_source_store::SourceOrigin,
        parsed: &crate::strm::StrmPath,
        meta: &MediaMeta,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();

        // 解析目录结构：../Series Name/Season NN/Episode.strm
        // 或扁平结构：../Series Name/Series Name S2E01.mkv
        let parent = strm_path.parent().unwrap();
        let grandparent = parent.parent();
        let season_dir = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let season_from_dir = filename::parse_season_folder(season_dir);

        // 若父目录是季目录 → series=祖父目录、season=目录名；
        // 否则父目录即剧名目录 → series=父目录、season=文件名解析。
        let (series_dir_path, series_name, mut season_number) = if season_from_dir >= 0 {
            let gp = grandparent.unwrap_or(parent);
            let series = gp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Unknown Series")
                .to_string();
            (gp, series, season_from_dir)
        } else {
            (parent, season_dir.to_string(), pn.season)
        };
        if season_from_dir < 0 && season_number <= 0 {
            // 仅扁平结构回退:此时 season_number 取自文件名 pn.season,0 是「未知」哨兵
            // (无 Option,无法区分真第0季),保守回退第1季。
            // 季目录结构(S00/Season 0)的 0 是合法 Specials 季,保留,不并入第一季。
            season_number = 1;
        }
        // series 磁盘目录锚（归一化绝对路径）：同一剧跨扫描稳定、新增集文件同目录，
        // 供 upsert_series_item 复用，替代会被刮削改写的 title。
        let series_dir = series_dir_path
            .canonicalize()
            .map(|p| normalize_canonical_path(&p))
            .unwrap_or_else(|_| series_dir_path.to_string_lossy().replace('\\', "/"));

        // 集号：优先文件名解析，回退纯数字
        let episode_number: i64 = if pn.episode > 0 {
            pn.episode
        } else {
            title.parse::<i64>().unwrap_or(1)
        };

        // 查找同 stem NFO
        let stem = strm_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let nfo = nfo_files
            .iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(stem))
            .and_then(|p| nfo::read_nfo(p));

        // 1. 创建/获取 Series item。以剧集磁盘目录 source_dir 为稳定身份锚复用，
        //    避免 series.title 被刮削改写后按目录名失配 → 重复建整棵
        //    series/season/episode；新增一集文件也命中同一目录，不再重复建 series。
        let series_item_id = self
            .upsert_series_item(library_id, &series_name, &series_dir)
            .await?;

        // NFO Series 元数据（从 strm 所在目录逐级向上找 tvshow.nfo）
        let series_nfo = self
            .find_tvshow_nfo(strm_path)
            .and_then(|p| nfo::read_nfo(&p));
        if let Some(ref snfo) = series_nfo {
            self.update_item_meta(
                series_item_id,
                &series_name,
                snfo.description.as_deref(),
                snfo.air_date.as_deref(),
                snfo.year,
                snfo.tmdb_id.as_deref(),
                snfo.imdb_id.as_deref(),
                snfo.tvdb_id.as_deref(),
                snfo.runtime,
                snfo.tagline.as_deref(),
                snfo.status.as_deref(),
                snfo.official_rating.as_deref(),
                snfo.community_rating,
            )
            .await;
            // Series 富元数据兜底：分类/制片/标签/演员/海报/背景。
            self.apply_nfo_relations(series_item_id, snfo).await;
        }

        // TMDB Series 刮削不在扫描期执行（元数据分离）：Scrape 阶段消费
        // series 的 pending 状态时按季集派生回填；NFO tmdb_id 已写入，走按 ID 快路径。

        // 2. 创建/获取 Season item
        let (season_item_id, _) = self
            .upsert_item(
                library_id,
                "season",
                Some(series_item_id),
                &format!("Season {season_number}"),
                Some(season_number),
                None,
                false,
            )
            .await?;

        // 3. 创建/获取 Episode item
        //    先尝试虚拟条目实体化：若 TMDB 刮削已创建 is_virtual=1 的占位集，
        //    本地文件命中后直接实体化（is_virtual=0），避免重复建条目。
        //    仅明确存在同 stem 本地 NFO 标题时才允许覆盖虚拟行已有 TMDB 标题。
        let nfo_title = nfo
            .as_ref()
            .and_then(|n| n.title.as_deref())
            .filter(|t| !t.is_empty());
        let episode_title = nfo_title.unwrap_or(title).to_string();
        let (episode_item_id, created) = if let Some(virtual_id) =
            scrape_store::materialize_virtual_episode(
                &self.db,
                season_item_id,
                episode_number,
                nfo_title,
            )
            .await?
        {
            (virtual_id, false)
        } else {
            self.upsert_item(
                library_id,
                "episode",
                Some(season_item_id),
                &episode_title,
                Some(season_number),
                Some(episode_number),
                nfo_title.is_some(),
            )
            .await?
        };

        // 新出现的真实集：给已刮削剧集排一次必要刷新（只把剧集置回 pending，保留既有
        // 子项状态与元数据，避免每次重扫/全量重刮）；虚拟集实体化不需要刷新。
        if created
            && let Err(e) = scrape_store::request_series_refresh(&self.db, series_item_id).await
        {
            tracing::warn!(
                series_id = series_item_id,
                error = %e,
                "新增真实集触发剧集刷新失败"
            );
        }

        // 合并集（E03-E04）：为 episode+1..=episode_end 创建虚拟占位集
        if pn.episode_end > pn.episode {
            let now_v = emrs_core::emby::format_time_now();
            for ep_num in (pn.episode + 1)..=pn.episode_end {
                let placeholder = scrape_store::VirtualEpisode {
                    library_id,
                    season_item_id,
                    season_number,
                    episode_number: ep_num,
                    title: &episode_title,
                    date_air: None,
                    description: None,
                    runtime_secs: None,
                    community_rating: None,
                    now: &now_v,
                };
                if let Err(e) = scrape_store::insert_virtual_episode(&self.db, &placeholder).await {
                    tracing::warn!(
                        series_name,
                        season_number,
                        episode_number = ep_num,
                        error = %e,
                        "合并集虚拟占位写入失败"
                    );
                }
            }
        }

        // 单集 NFO 元数据
        if let Some(ref en) = nfo {
            self.update_item_meta(
                episode_item_id,
                &episode_title,
                en.description.as_deref(),
                en.air_date.as_deref(),
                en.year,
                en.tmdb_id.as_deref(),
                en.imdb_id.as_deref(),
                en.tvdb_id.as_deref(),
                en.runtime,
                en.tagline.as_deref(),
                en.status.as_deref(),
                en.official_rating.as_deref(),
                en.community_rating,
            )
            .await;
        }

        // 4. 落 media_source：同源保留/原地刷新，同集不同来源追加并存，不删旧源。
        let name = strm_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let matched = self
            .find_existing_source(library_id, origin, parsed)
            .await?;
        let (media_source_id, reused) = self
            .save_source(episode_item_id, name, parsed, origin, meta, &now, matched)
            .await?;

        // 外挂附件：字幕（内嵌流已存 media_source.metadata，不再写 external_subtitle）。
        // attach 幂等，复用/新插都跑以补齐新增字幕文件。
        self.attach_subtitles_by_stem(media_source_id, stem, subtitle_files)
            .await;

        // 单集 NFO 富元数据兜底：分类/制片/标签/演员/海报（幂等）。
        if let Some(ref en) = nfo {
            self.apply_nfo_relations(episode_item_id, en).await;
        }

        if reused {
            info!(
                series_name,
                season_number, episode_number, "跳过重复剧集源（保留既有 media_source）"
            );
            stats.skipped += 1;
        } else {
            info!(
                series_name,
                season_number, episode_number, media_source_id, "导入剧集"
            );
            if stats.series == 0 {
                stats.series += 1;
            }
            stats.episodes += 1;
            stats.media += 1;
        }
        self.throttle_scan_write().await;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 辅助方法
    // -----------------------------------------------------------------------

    /// 扫描写库节流：每处理 `yield_every_files` 个文件，主动 `wal_checkpoint(TRUNCATE)`
    /// 把 WAL 刷回主库并截断（释放 WAL 增长、给等待中的读者/认证写一个干净窗口），
    /// 再休眠 `yield_ms` 让出 sqlite 写锁。`yield_every_files=0` 时直接返回（不节流）。
    ///
    /// 仅在持 SCAN_MUTEX 的扫描路径调用，file_counter 无跨任务竞争。
    async fn throttle_scan_write(&self) {
        if self.yield_every_files == 0 || self.yield_ms == 0 {
            return;
        }
        let n = self
            .file_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if !n.is_multiple_of(self.yield_every_files) {
            return;
        }
        // checkpoint 失败不致命（WAL 会自行在增长阈值时 checkpoint），忽略错误。
        let _ = self.db.checkpoint_truncate().await;
        tokio::time::sleep(std::time::Duration::from_millis(self.yield_ms)).await;
    }

    /// 创建或获取 library + library_path 记录。委托 [`crate::stores::library_store`]。
    async fn upsert_library(&self, name: &str, path: &str) -> Result<i64> {
        crate::stores::library_store::get_or_create_by_path(&self.db, name, path).await
    }

    /// 创建或获取 item 记录（type=movie/series/season/episode，parent_id 自引用树）。
    ///
    /// 唯一键：
    /// - movie: (library_id, title)
    /// - series: (library_id, title)
    /// - season: (parent_id, season_number)
    /// - episode: (parent_id, episode_number)
    ///
    /// 返回 `(id, 是否本次新建)`。已有集仅在 `refresh_title`（存在明确本地 NFO 标题）
    /// 时才更新标题，避免无 NFO 重扫覆盖已刮削标题；其它类型标题保持不动。
    #[allow(clippy::too_many_arguments)]
    async fn upsert_item(
        &self,
        library_id: i64,
        item_type: &str,
        parent_id: Option<i64>,
        title: &str,
        season_number: Option<i64>,
        episode_number: Option<i64>,
        refresh_title: bool,
    ) -> Result<(i64, bool)> {
        let now = emrs_core::emby::format_time_now();

        // 查询已有行（按 type 区分唯一键）
        let existing: Option<i64> =
            match item_type {
                "movie" | "series" => sqlx::query_scalar(
                    "SELECT id FROM item WHERE library_id = ? AND type = ? AND title = ? LIMIT 1",
                )
                .bind(library_id)
                .bind(item_type)
                .bind(title)
                .fetch_optional(self.db.pool())
                .await?,
                "season" => {
                    sqlx::query_scalar(
                        "SELECT id FROM item WHERE parent_id = ? AND type = 'season' \
                     AND season_number = ? LIMIT 1",
                    )
                    .bind(parent_id.unwrap_or(0))
                    .bind(season_number.unwrap_or(0))
                    .fetch_optional(self.db.pool())
                    .await?
                }
                "episode" => {
                    sqlx::query_scalar(
                        "SELECT id FROM item WHERE parent_id = ? AND type = 'episode' \
                     AND episode_number = ? LIMIT 1",
                    )
                    .bind(parent_id.unwrap_or(0))
                    .bind(episode_number.unwrap_or(0))
                    .fetch_optional(self.db.pool())
                    .await?
                }
                _ => None,
            };

        if let Some(id) = existing {
            // 仅明确本地 NFO 提供标题时才更新已有集标题。
            if item_type == "episode" && refresh_title {
                sqlx::query("UPDATE item SET title = ?, updated_at = ? WHERE id = ?")
                    .bind(title)
                    .bind(&now)
                    .bind(id)
                    .execute(self.db.pool())
                    .await?;
            }
            Ok((id, false))
        } else {
            let id = insert::insert_returning_id(
                self.db.pool(),
                self.db.dialect(),
                "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
                 season_number, episode_number, created_at, updated_at) \
                 VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8) RETURNING id",
                "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
                 season_number, episode_number, created_at, updated_at) \
                 VALUES (?, ?, ?, 'pending', ?, ?, ?, ?, ?)",
                |q| {
                    q.bind(item_type)
                        .bind(parent_id)
                        .bind(library_id)
                        .bind(title)
                        .bind(season_number)
                        .bind(episode_number)
                        .bind(&now)
                        .bind(&now)
                },
            )
            .await
            .context("插入 item 失败")?;
            Ok((id, true))
        }
    }

    /// 创建或获取 series 条目,以剧集磁盘目录 `source_dir` 为稳定身份锚。
    ///
    /// series.title 会被 Scrape 改写为 TMDB 标题,不能作跨扫描去重键;而剧集在磁盘上的
    /// 目录对同一剧稳定、且新增一集文件仍落在同目录下。匹配顺序:
    /// 1. 按 (library_id, type='series', source_dir) 命中 → 复用;
    /// 2. 未命中再按 title 命中(兼容 source_dir 引入前的历史 NULL 行)→ 回填 source_dir 后复用;
    /// 3. 都未命中 → 新建并写入 source_dir。
    ///
    /// 注:并发重复由外层 SCAN_MUTEX 串行化 + SELECT-then-INSERT 保证(schema 无唯一约束兜底)。
    async fn upsert_series_item(
        &self,
        library_id: i64,
        series_name: &str,
        series_dir: &str,
    ) -> Result<i64> {
        let now = emrs_core::emby::format_time_now();

        if let Some(id) = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM item WHERE library_id = ? AND type = 'series' AND source_dir = ? LIMIT 1",
        )
        .bind(library_id)
        .bind(series_dir)
        .fetch_optional(self.db.pool())
        .await?
        {
            return Ok(id);
        }

        // 兼容历史行:source_dir 列引入前建的 series 该列为 NULL,按 title 命中则回填并复用。
        if let Some(id) = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM item WHERE library_id = ? AND type = 'series' \
             AND source_dir IS NULL AND title = ? LIMIT 1",
        )
        .bind(library_id)
        .bind(series_name)
        .fetch_optional(self.db.pool())
        .await?
        {
            let _ = sqlx::query("UPDATE item SET source_dir = ?, updated_at = ? WHERE id = ?")
                .bind(series_dir)
                .bind(&now)
                .bind(id)
                .execute(self.db.pool())
                .await;
            return Ok(id);
        }

        let id = insert::insert_returning_id(
            self.db.pool(),
            self.db.dialect(),
            "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
             source_dir, created_at, updated_at) \
             VALUES ('series', NULL, $1, 'pending', $2, $3, $4, $5) RETURNING id",
            "INSERT INTO item (type, parent_id, library_id, scrape_status, title, \
             source_dir, created_at, updated_at) \
             VALUES ('series', NULL, ?, 'pending', ?, ?, ?, ?)",
            |q| {
                q.bind(library_id)
                    .bind(series_name)
                    .bind(series_dir)
                    .bind(&now)
                    .bind(&now)
            },
        )
        .await
        .context("插入 series item 失败")?;
        Ok(id)
    }

    /// 合并更新 item 元数据（COALESCE 语义：仅填充非空字段，不覆盖已有值）。
    #[allow(clippy::too_many_arguments)]
    async fn update_item_meta(
        &self,
        id: i64,
        title: &str,
        description: Option<&str>,
        date_air: Option<&str>,
        year: Option<i32>,
        tmdb_id: Option<&str>,
        imdb_id: Option<&str>,
        tvdb_id: Option<&str>,
        runtime: Option<i64>,
        tagline: Option<&str>,
        status: Option<&str>,
        official_rating: Option<&str>,
        community_rating: Option<f64>,
    ) {
        let now = emrs_core::emby::format_time_now();
        // NFO `<runtime>` 是分钟，DB 约定存秒（×60，与 TMDB 刮削路径一致）。
        let runtime_secs = runtime.map(|m| m * 60);
        let sort = sort_title(title);
        let _ = sqlx::query(
            "UPDATE item SET \
             description = COALESCE(?, description), \
             date_air = COALESCE(?, date_air), \
             tmdb_id = COALESCE(?, tmdb_id), \
             imdb_id = COALESCE(?, imdb_id), \
             tvdb_id = COALESCE(?, tvdb_id), \
             runtime = COALESCE(?, runtime), \
             production_year = COALESCE(?, production_year), \
             sort_title = COALESCE(?, sort_title), \
             tagline = COALESCE(?, tagline), \
             status = COALESCE(?, status), \
             official_rating = COALESCE(?, official_rating), \
             community_rating = COALESCE(?, community_rating), \
             updated_at = ? WHERE id = ?",
        )
        .bind(description)
        .bind(date_air)
        .bind(tmdb_id)
        .bind(imdb_id)
        .bind(tvdb_id)
        .bind(runtime_secs)
        .bind(year.map(|y| y as i64))
        .bind(sort.as_str())
        .bind(tagline)
        .bind(status)
        .bind(official_rating)
        .bind(community_rating)
        .bind(&now)
        .bind(id)
        .execute(self.db.pool())
        .await;
    }

    /// 从媒体文件所在目录逐级向上查找 `tvshow.nfo`（剧集系列级元数据）。
    ///
    /// Kodi 约定 `tvshow.nfo` 放在系列根目录，而 strm / 视频常在 `系列/Season N/`
    /// 下——当前目录的 NFO 列表只有单集 nfo，故必须回溯祖先目录取最近命中的一层。
    fn find_tvshow_nfo(&self, media_path: &Path) -> Option<PathBuf> {
        let mut dir = media_path.parent()?;
        loop {
            let candidate = dir.join("tvshow.nfo");
            if candidate.is_file() {
                return Some(candidate);
            }
            dir = dir.parent()?;
        }
    }

    /// 同库来源匹配：先 `origin_path`；仅旧库 `origin_path IS NULL` 时按旧播放目标回退。
    async fn find_existing_source(
        &self,
        library_id: i64,
        origin: &scan_source_store::SourceOrigin,
        parsed: &crate::strm::StrmPath,
    ) -> Result<Option<scan_source_store::ScanSourceRow>> {
        if let Some(row) =
            scan_source_store::find_by_origin(&self.db, library_id, &origin.path).await?
        {
            return Ok(Some(row));
        }
        scan_source_store::find_legacy_by_target(&self.db, library_id, &parsed.path_url).await
    }

    /// 落一条媒体源并返回 `(media_source.id, 是否复用未变的旧源)`。
    ///
    /// - 旧库空来源回填：只补 origin_path/指纹，保留 uuid 与旧探测元数据。
    /// - 同一来源且指纹、播放目标、协议均未变：不写库（重扫不重置探测状态）。
    /// - 同一来源被替换或目标改变：原地刷新并复位旧探测信息，uuid 与条目归属不变。
    /// - 其它：追加新源（新 uuid），绝不删除同条目既有来源。
    #[allow(clippy::too_many_arguments)]
    async fn save_source(
        &self,
        item_id: i64,
        name: &str,
        parsed: &crate::strm::StrmPath,
        origin: &scan_source_store::SourceOrigin,
        meta: &MediaMeta,
        now: &str,
        matched: Option<scan_source_store::ScanSourceRow>,
    ) -> Result<(i64, bool)> {
        let scanned = scan_source_store::ScannedSource {
            item_id,
            name: name.to_string(),
            target: scan_source_store::PlaybackTarget::from_parsed(
                &parsed.path_type,
                &parsed.path_url,
            ),
            origin: origin.clone(),
            container: meta.container.clone(),
            file_size: meta.file_size,
        };
        if let Some(src) = matched {
            if src.origin_path.is_none() {
                scan_source_store::backfill_origin(&self.db, src.id, origin, now).await?;
                return Ok((src.id, true));
            }
            let same_origin =
                src.origin_mtime_ns == origin.mtime_ns && src.origin_size == origin.size;
            let same_target = src.protocol == scanned.target.protocol
                && src.path.as_deref() == scanned.target.path.as_deref()
                && src.remote_path.as_deref() == scanned.target.remote_path.as_deref();
            if same_origin && same_target {
                return Ok((src.id, true));
            }
            scan_source_store::refresh_source(&self.db, src.id, &scanned, now).await?;
            return Ok((src.id, false));
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        let id = scan_source_store::insert_source(&self.db, &scanned, &uuid, now).await?;
        Ok((id, false))
    }

    /// 按文件名前缀匹配并关联同目录字幕文件到 media_source（外部字幕）。
    async fn attach_subtitles_by_stem(
        &self,
        media_source_id: i64,
        stem: &str,
        subtitle_files: &[PathBuf],
    ) {
        let now = emrs_core::emby::format_time_now();

        for sub in subtitle_files {
            let name = sub.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with(stem) {
                continue;
            }
            let codec = sub
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let path_url = sub.to_string_lossy().replace('\\', "/");
            // 文件名强制字幕标记（如 Movie.eng.forced.srt）→ is_forced=1
            let is_forced = has_forced_marker(name);

            // 幂等：同 media_source_id + path 的外部字幕已存在则跳过
            let existing: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM external_subtitle WHERE media_source_id = ? AND path = ? LIMIT 1",
            )
            .bind(media_source_id)
            .bind(&path_url)
            .fetch_optional(self.db.pool())
            .await
            .unwrap_or(None);
            if let Some(id) = existing {
                // 已存在：同步强制标记（文件名改动后重扫生效）
                let _ = sqlx::query(
                    "UPDATE external_subtitle SET is_forced = ?, updated_at = ? WHERE id = ?",
                )
                .bind(is_forced as i64)
                .bind(&now)
                .bind(id)
                .execute(self.db.pool())
                .await;
                continue;
            }
            let _ = sqlx::query(
                "INSERT INTO external_subtitle (media_source_id, codec, display_title, \
                 is_forced, path, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(media_source_id)
            .bind(&codec)
            .bind(name)
            .bind(is_forced as i64)
            .bind(&path_url)
            .bind(&now)
            .bind(&now)
            .execute(self.db.pool())
            .await;
        }
    }

    /// 幂等关联一张图片（primary / backdrop）到 item。
    async fn attach_image(&self, item_id: i64, image_type: &str, path_url: &str) {
        self.attach_image_for("item", item_id, image_type, path_url)
            .await;
    }

    /// 幂等关联一张图片到任意对象（`parent_type`：'item' / 'people'）。
    /// 同 (parent_type, parent_id, image_type) 已存在则更新 URL，否则插入。委托 [`image_store`]。
    async fn attach_image_for(
        &self,
        parent_type: &str,
        parent_id: i64,
        image_type: &str,
        path_url: &str,
    ) {
        if path_url.is_empty() {
            return;
        }
        image_store::upsert_image_url(
            &self.db,
            parent_type,
            parent_id,
            &image_type.to_ascii_lowercase(),
            path_url,
        )
        .await;
    }

    /// 批量关联 backdrop 图片（先删旧再插新，最多 `max_count` 张，按 vote_average 降序）。
    /// 图片选择/排序/URL 构造留在此，落库委托 [`image_store`]。
    pub async fn attach_backdrops(
        &self,
        item_id: i64,
        backdrops: &[crate::tmdb::TmdbImage],
        max_count: usize,
    ) {
        image_store::delete_images_of_type(&self.db, "item", item_id, "backdrop").await;
        let mut sorted: Vec<&crate::tmdb::TmdbImage> = backdrops.iter().collect();
        sorted.sort_by(|a, b| {
            b.vote_average
                .unwrap_or(0.0)
                .partial_cmp(&a.vote_average.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let now = emrs_core::emby::format_time_now();
        for img in sorted.iter().take(max_count) {
            if img.file_path.is_empty() {
                continue;
            }
            let url = format!("https://image.tmdb.org/t/p/w1280{}", img.file_path);
            image_store::insert_backdrop(&self.db, item_id, &url, &now).await;
        }
    }
}

/// 外挂字幕文件名是否带强制字幕标记（分隔符包围的 forced 标签，
/// 如 `Movie.eng.forced.srt` / `Movie-forced-zh.srt`）。与外部字幕语言推断同用点分标签约定。
fn has_forced_marker(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // 尾部 `.forced.{ext}` 先剥掉字幕扩展名，再补一个分隔符让末尾标签也能命中包围式匹配
    let body = ["srt", "ass", "ssa", "vtt"]
        .iter()
        .find_map(|ext| lower.strip_suffix(&format!(".{ext}")))
        .unwrap_or(&lower);
    let padded = format!("{body}.");
    padded.contains(".forced.") || padded.contains("-forced-") || padded.contains("_forced_")
}

/// 多信号媒体类型分类：复用已解析的 `pn`（不再重复拆扩展名）；父目录为季目录也算剧集。
fn is_episode_media(path: &Path, pn: &filename::ParsedName) -> bool {
    if pn.episode > 0 {
        return true;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|dir| filename::parse_season_folder(dir) >= 0)
}

/// 取第一个非空 provider id（NFO 优先，其次文件名）。
fn first_non_empty(primary: Option<&str>, fallback: Option<&str>) -> Option<String> {
    primary
        .into_iter()
        .chain(fallback)
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_string)
}

/// 读取实际扫描文件（本地视频或 `.strm`）的来源身份：规范路径 + mtime 纳秒 + 大小。
///
/// 使用异步文件系统；规范化或 metadata/mtime 失败一律向上传播，不能以空指纹继续，
/// 否则会把已有探测结果误判为“来源变更”而清空。
async fn source_origin(path: &Path) -> Result<scan_source_store::SourceOrigin> {
    let canonical = tokio::fs::canonicalize(path)
        .await
        .with_context(|| format!("规范化来源文件路径失败: {}", path.display()))?;
    let meta = tokio::fs::metadata(&canonical)
        .await
        .with_context(|| format!("读取来源文件元数据失败: {}", path.display()))?;
    let modified = meta
        .modified()
        .with_context(|| format!("读取来源文件修改时间失败: {}", path.display()))?;
    let elapsed = modified
        .duration_since(std::time::UNIX_EPOCH)
        .with_context(|| format!("来源文件修改时间早于 UNIX 纪元: {}", path.display()))?;
    let mtime_ns =
        i64::try_from(elapsed.as_nanos()).context("来源文件修改时间超出 i64 纳秒范围")?;
    let size = i64::try_from(meta.len()).context("来源文件大小超出 i64 范围")?;
    Ok(scan_source_store::SourceOrigin {
        path: normalize_canonical_path(&canonical),
        mtime_ns: Some(mtime_ns),
        size: Some(size),
    })
}

/// Emby `SortName` 推导：把英文冠词（The/A/An）移到末尾（"The Matrix" → "Matrix, The"），
/// 中文/日文等无冠词标题原样返回。空标题按原样处理。
pub fn sort_title(title: &str) -> String {
    let t = title.trim();
    for (art, sep) in [("The ", ", The"), ("A ", ", A"), ("An ", ", An")] {
        if let Some(rest) = t.strip_prefix(art) {
            return format!("{}{}", rest.trim(), sep);
        }
    }
    t.to_string()
}

/// 归一化 `std::fs::canonicalize` 后的路径为干净的正斜杠绝对路径字符串。
///
/// Windows 上 `canonicalize` 返回带 `\\?\`（本地盘）或 `\\?\UNC\`（网络路径）
/// 前缀的 verbatim 路径，直接入库会变成 `//?/D:/...` 这种异常形式，且与
/// `media_source.path` 的归一化不一致。此处剥掉前缀并统一正斜杠，保证库路径
/// 与媒体路径可比对、可去重。admin 建库/改库与扫描器 `scan_path` 共用此函数。
pub fn normalize_canonical_path(canon: &Path) -> String {
    let s = canon.to_string_lossy();
    let stripped: String = match s.strip_prefix(r"\\?\UNC\") {
        // \\?\UNC\server\share -> \\server\share
        Some(rest) => format!(r"\\{}", rest),
        None => match s.strip_prefix(r"\\?\") {
            // \\?\D:\path -> D:\path
            Some(rest) => rest.to_string(),
            None => s.into_owned(),
        },
    };
    stripped.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_filename_delegates_to_filename_module() {
        // 年份/集号提取由 filename.rs 承担；此处验证 classify_media 的多信号分类。
        let movie = Path::new("/lib/My Movie (2020).mkv");
        assert!(!scanner_classify(movie));

        let episode = Path::new("/lib/My Show/My Show S2E01.mkv");
        assert!(scanner_classify(episode));

        // 父目录为季目录 → 剧集
        let in_season = Path::new("/lib/My Show/Season 2/ep01.mkv");
        assert!(scanner_classify(in_season));
    }

    /// 异步来源读取成功取得指纹；文件缺失必须返回错误而非空指纹。
    #[tokio::test]
    async fn source_origin_is_async_and_reports_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("origin.mkv");
        std::fs::write(&file, b"abc").unwrap();
        let origin = source_origin(&file).await.unwrap();
        assert_eq!(origin.size, Some(3));
        assert!(origin.mtime_ns.is_some());
        assert!(origin.path.ends_with("/origin.mkv"));

        let missing = dir.path().join("missing.mkv");
        assert!(
            source_origin(&missing).await.is_err(),
            "stat 失败必须返回错误，不能以空指纹覆盖已探测信息"
        );
    }

    #[test]
    fn forced_marker_detected_from_subtitle_filename() {
        // 点分/横杠/下划线包围的 forced 标签；末尾标签先剥扩展名命中
        assert!(has_forced_marker("Movie.eng.forced.srt"));
        assert!(has_forced_marker("Movie.2020.1080p.forced.ass"));
        assert!(has_forced_marker("Movie-forced-zh.srt"));
        assert!(has_forced_marker("Movie_forced_.vtt"));
        assert!(has_forced_marker("Movie.FORCED.ssa"));
        // 非标签形式不误判：普通字幕/标题含 forced 子串（无分隔符包围）
        assert!(!has_forced_marker("Movie.srt"));
        assert!(!has_forced_marker("Movie.eng.srt"));
        assert!(!has_forced_marker("Unforced Love.chs.srt"));
        assert!(!has_forced_marker("forced.srt"));
    }

    #[test]
    fn normalize_canonical_strips_verbatim_prefix() {
        // Windows 本地盘 verbatim 前缀 \\?\ 被剥掉
        assert_eq!(
            normalize_canonical_path(Path::new(r"\\?\D:\media\movies")),
            "D:/media/movies"
        );
        // 无前缀路径仅做反斜杠 -> 正斜杠归一
        assert_eq!(
            normalize_canonical_path(Path::new(r"D:\media\movies")),
            "D:/media/movies"
        );
        // Windows UNC verbatim 前缀 \\?\UNC\ 还原为 \\ 形式
        assert_eq!(
            normalize_canonical_path(Path::new(r"\\?\UNC\server\share\dir")),
            "//server/share/dir"
        );
    }

    #[test]
    fn sort_title_moves_articles() {
        assert_eq!(sort_title("The Matrix"), "Matrix, The");
        assert_eq!(sort_title("A Quiet Place"), "Quiet Place, A");
        assert_eq!(sort_title("An American Werewolf"), "American Werewolf, An");
        assert_eq!(sort_title("The"), "The");
        assert_eq!(
            sort_title("  The Shawshank Redemption  "),
            "Shawshank Redemption, The"
        );
        // 中文/日文标题原样
        assert_eq!(sort_title("爱书的下克上"), "爱书的下克上");
        assert_eq!(sort_title("我心里危险的东西"), "我心里危险的东西");
    }

    fn scanner_classify(path: &Path) -> bool {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let parsed = filename::parse_filename(stem);
        is_episode_media(path, &parsed)
    }
}

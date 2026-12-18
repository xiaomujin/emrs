//! 媒体源缺失检测与宽限期清理。
//!
//! 只检查归属指定媒体库、协议为已知值（`file` / `url` / `strm`）的 `media_source`：
//! - 有 `origin_path` 的新源只按来源文件（本地视频或 `.strm` 本身）判断，不检查目标或
//!   远端地址、不请求网络；无 `origin_path` 的旧库只剩本地普通文件回退 `path`，旧 `.strm`
//!   一律保留；
//! - 参与检查的本地路径经 [`emrs_core::playback::local_file_path`] 解释，必须绝对且不含 `..`；
//! - 用 `Path::starts_with` 按路径组件匹配该库最长的已注册挂载根，不做字符串 LIKE；
//! - 按 id 游标分页并逐页检查；内存只保留每个挂载点的一个可读常规文件见证与缺失候选；
//! - 只把 `NotFound` 当作缺失候选；其它 IO 错误与未匹配路径一律保留；
//! - 每个挂载点独立判定健康：根不可读，或挂载点内没有可读常规文件作见证时，
//!   不清理该挂载点下的任何源；
//! - 缺失只在内存里跟踪首次缺失时间与确认次数，至少两次独立检查且超过宽限期后，
//!   删除前再核实根、见证与文件仍可用，最后交给 [`remove_if_unchanged`] 在事务内
//!   按快照身份条件删除。

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use emrs_core::playback::local_file_path;
use emrs_infra::db::Db;
use emrs_infra::stores::cleanup_store::{CleanupSource, list_local_sources, remove_if_unchanged};
use emrs_infra::stores::library_store;
use tracing::info;

/// 每页读取本库本地媒体源的条数。
const SOURCE_PAGE: i64 = 128;

/// 单次文件探测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// 路径存在且是常规文件（元数据可读）。
    Present,
    /// 文件不存在（`NotFound`）。
    Missing,
    /// 其它 IO 错误，或存在但不是常规文件。
    Other,
}

/// 一条源在本进程内连续缺失的跟踪记录。
#[derive(Debug, Clone)]
struct MissingRecord {
    source: CleanupSource,
    first_seen: Instant,
    checks: u32,
}

/// 仅内存的缺失源跟踪器；进程重启即清空并重新计时。
#[derive(Debug, Default)]
pub(crate) struct CleanupTracker {
    missing: Mutex<HashMap<i64, MissingRecord>>,
}

impl CleanupTracker {
    /// 短暂加锁取记录表；只在同步临界区使用，绝不跨 `.await` 持有。
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, MissingRecord>> {
        self.missing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 清除一条源的缺失记录（文件恢复或本次无法确认时调用）。
    fn forget(&self, source_id: i64) {
        self.lock().remove(&source_id);
    }

    /// 清除某媒体库的全部缺失记录（本轮该库扫描失败后调用，不能沿用旧计时）。
    pub(crate) fn forget_library(&self, library_id: i64) {
        self.lock()
            .retain(|_, record| record.source.library_id != library_id);
    }

    /// 记录一次缺失观察；返回是否同时满足「至少两次独立检查」与宽限期。
    fn note_missing(&self, source: &CleanupSource, now: Instant, grace: Duration) -> bool {
        let mut map = self.lock();
        let record = map.entry(source.id).or_insert_with(|| MissingRecord {
            source: source.clone(),
            first_seen: now,
            checks: 0,
        });
        if !same_source(&record.source, source) {
            *record = MissingRecord {
                source: source.clone(),
                first_seen: now,
                checks: 0,
            };
        }
        record.checks = record.checks.saturating_add(1);
        record.checks >= 2 && now.saturating_duration_since(record.first_seen) >= grace
    }

    /// 只保留本轮仍缺失的源记录，丢弃已恢复、已替换或不再列出的旧源。
    fn prune_library(&self, library_id: i64, still_missing: &HashSet<i64>) {
        self.lock().retain(|id, record| {
            record.source.library_id != library_id || still_missing.contains(id)
        });
    }
}

/// 两条快照是否仍是同一个源（任何身份字段变化都视为新源、重新计时）。
fn same_source(left: &CleanupSource, right: &CleanupSource) -> bool {
    left.id == right.id
        && left.item_id == right.item_id
        && left.library_id == right.library_id
        && left.uuid == right.uuid
        && left.path == right.path
        && left.remote_path == right.remote_path
        && left.name == right.name
        && left.protocol == right.protocol
        && left.origin_path == right.origin_path
        && left.origin_mtime_ns == right.origin_mtime_ns
        && left.origin_size == right.origin_size
}

/// 把存储路径解释成可检查的本地路径；空值、相对路径、未解析的远端 URL 与含 `..`
/// 的路径都不视为可检查的本地源位置，保持原记录、不进入候选。
fn local_source_path(raw: &str) -> Option<PathBuf> {
    let local = local_file_path(raw);
    let path = Path::new(local.as_ref());
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    Some(path.to_path_buf())
}

/// 按名称后缀识别 `.strm` 源；仅用于无 `origin_path` 的旧库行保护。
fn is_strm_source(source: &CleanupSource) -> bool {
    Path::new(&source.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

/// 选取清理时需在本地核对存在性的路径。
///
/// 有 `origin_path` 的新源只核对来源文件（本地视频或 `.strm` 本身），绝不检查目标或
/// 远端 URL；无来源记录的旧库行中，只有本地普通文件回退到 `path`，旧 `.strm` 保留。
fn cleanup_path(source: &CleanupSource) -> Option<PathBuf> {
    if !matches!(source.protocol.as_str(), "file" | "url" | "strm") {
        return None;
    }
    if let Some(origin) = source.origin_path.as_deref() {
        return local_source_path(origin);
    }
    if source.protocol != "file" || is_strm_source(source) {
        return None;
    }
    source.path.as_deref().and_then(local_source_path)
}

/// 在库的注册根中按路径组件取最长匹配；`Path::starts_with` 不会把 `/lib2` 当成 `/lib`。
fn longest_mount(path: &Path, roots: &[PathBuf]) -> Option<usize> {
    roots
        .iter()
        .enumerate()
        .filter(|(_, root)| root.is_absolute() && path.starts_with(root))
        .max_by_key(|(_, root)| root.components().count())
        .map(|(index, _)| index)
}

/// 挂载根必须是可读取的真实目录；不可用（不存在、不是目录、读目录失败）时保留整组源。
async fn mount_available(root: &Path) -> bool {
    match tokio::fs::metadata(root).await {
        Ok(meta) if meta.is_dir() => tokio::fs::read_dir(root).await.is_ok(),
        _ => false,
    }
}

/// 只把 `NotFound` 归为缺失候选；常规文件为在线，其它情况（包括目录）归为异常。
async fn probe(path: &Path) -> Probe {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => Probe::Present,
        Ok(_) => Probe::Other,
        Err(error) if error.kind() == ErrorKind::NotFound => Probe::Missing,
        Err(_) => Probe::Other,
    }
}

/// 见证必须是可读的常规文件：元数据是文件且能以只读方式打开。
async fn readable_file(path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => tokio::fs::File::open(path).await.is_ok(),
        _ => false,
    }
}

/// 单个挂载点在本轮流式检查中的最小状态：一个见证与缺失候选。
struct MountState {
    root: PathBuf,
    available: bool,
    witness: Option<PathBuf>,
    missing: Vec<(CleanupSource, PathBuf)>,
}

/// 检查单个媒体库内的本地源缺失，并清理已两次确认且超过宽限期的源。
///
/// 逐页读取并立即探测，不收集整库在线行；返回实际删除的媒体源数量。
pub(crate) async fn sweep_library(
    db: &Db,
    library_id: i64,
    grace: Duration,
    tracker: &CleanupTracker,
) -> Result<usize> {
    let roots: Vec<PathBuf> = library_store::paths_of_library(db, library_id)
        .await?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let mut mounts = Vec::with_capacity(roots.len());
    for root in &roots {
        let available = mount_available(root).await;
        mounts.push(MountState {
            root: root.clone(),
            available,
            witness: None,
            missing: Vec::new(),
        });
    }

    let mut missing_ids = HashSet::new();
    let mut after_id = 0;
    loop {
        let page = list_local_sources(db, library_id, after_id, SOURCE_PAGE).await?;
        let Some(last_id) = page.last().map(|source| source.id) else {
            break;
        };
        let full_page = page.len() as i64 == SOURCE_PAGE;
        for source in page {
            let Some(path) = cleanup_path(&source) else {
                tracker.forget(source.id);
                continue;
            };
            let Some(index) = longest_mount(&path, &roots) else {
                tracker.forget(source.id);
                continue;
            };
            let mount = &mut mounts[index];
            if !mount.available {
                tracker.forget(source.id);
                continue;
            }
            match probe(&path).await {
                Probe::Present => {
                    tracker.forget(source.id);
                    if mount.witness.is_none() && readable_file(&path).await {
                        mount.witness = Some(path);
                    }
                }
                Probe::Other => tracker.forget(source.id),
                Probe::Missing => {
                    missing_ids.insert(source.id);
                    mount.missing.push((source, path));
                }
            }
        }
        after_id = last_id;
        if !full_page {
            break;
        }
    }

    let mut removed = 0;
    for mount in mounts {
        if mount.missing.is_empty() {
            continue;
        }
        let Some(witness) = mount.witness else {
            // 本挂载点没有任何在线见证（全量消失/离线）：整组保留并清除计时。
            for (source, _) in &mount.missing {
                tracker.forget(source.id);
            }
            continue;
        };
        // 跨页后统一复核根与见证，避免扫描期间挂载点/见证掉线后误删。
        if !mount.available || !mount_available(&mount.root).await || !readable_file(&witness).await
        {
            for (source, _) in &mount.missing {
                tracker.forget(source.id);
            }
            continue;
        }

        let now = Instant::now();
        for (source, path) in mount.missing {
            if !tracker.note_missing(&source, now, grace) {
                continue;
            }
            // 删除前再次核实根、见证与源文件仍满足条件。
            if !mount_available(&mount.root).await || !readable_file(&witness).await {
                tracker.forget(source.id);
                continue;
            }
            match probe(&path).await {
                Probe::Missing => {}
                Probe::Present | Probe::Other => {
                    tracker.forget(source.id);
                    continue;
                }
            }
            if remove_if_unchanged(db, &source).await? {
                removed += 1;
                info!(
                    library_id,
                    media_source_id = source.id,
                    "已清理确认缺失的媒体源"
                );
            }
            tracker.forget(source.id);
        }
    }
    tracker.prune_library(library_id, &missing_ids);
    Ok(removed)
}

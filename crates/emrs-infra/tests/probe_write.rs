//! 探测结果条件落库的真实 SQLite 回归：固定构造结果，另含可选的本地 ffmpeg 冒烟。
//! 不下载工具、不访问外网，也不以等待时长作为断言。

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use emrs_core::config::StorageConfig;
use emrs_infra::db::Db;
use emrs_infra::scanner::{ProbeOutcome, Scanner};
use emrs_infra::stores::media_store::{
    self, ProbeMode, ProbeSourceSnapshot, ProbeWrite, ProbeWriteOutcome,
};

const STREAMS: &str = r#"[{"stream_type":"Video","codec":"hevc","width":3840,"height":2160}]"#;
const CHAPTERS: &str = r#"[{"Name":"开场"}]"#;
const OLD_TIME: &str = "2026-01-01T00:00:00.0000000Z";

/// 固定构造一份完整的成功探测结果，避免测试依赖真实 ffprobe。
fn fill() -> ProbeWrite {
    ProbeWrite {
        success: true,
        metadata: Some(STREAMS.into()),
        chapters: Some(CHAPTERS.into()),
        file_duration: Some(321),
        ..ProbeWrite::default()
    }
}

/// 以指定模式保存固定结果并解包，便于逐场景断言写入结果。
async fn save(
    db: &Db,
    snapshot: &ProbeSourceSnapshot,
    write: &ProbeWrite,
    mode: ProbeMode,
) -> ProbeWriteOutcome {
    media_store::save_probe_result(db, snapshot, write, mode)
        .await
        .unwrap()
}

/// 读取 id=1 的完整探测快照，减少各场景重复的解包样板。
async fn load_snapshot(db: &Db) -> ProbeSourceSnapshot {
    media_store::get_probe_snapshot(db, 1)
        .await
        .unwrap()
        .unwrap()
}

/// 执行无需绑定参数的测试 SQL。
async fn exec(db: &Db, sql: &str) {
    sqlx::query(sql).execute(db.pool()).await.unwrap();
}

/// 仅检查 PATH 上的本地工具能否运行，不触发任何下载或网络请求。
fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// 新建单连接内存 SQLite 并跑完迁移，保证每个场景互相隔离。
async fn setup() -> Db {
    let cfg = StorageConfig {
        dsn: "sqlite::memory:".into(),
        max_connections: 1,
    };
    let db = Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    db
}

/// 插入一条已带完整可用探测结果的本地源，便于验证失败回写不会降级历史数据。
async fn good_source(db: &Db) {
    sqlx::query(
        "INSERT INTO media_source (id,uuid,item_id,name,status,protocol,path,origin_path,\
         origin_mtime_ns,origin_size,file_size,file_duration,container,metadata,chapters,updated_at) \
         VALUES (1,'u-1',7,'a.mkv','ok','file','/media/a.mkv','/media/a.mkv',10,20,456,123,'mkv',?,?,?)",
    )
    .bind(STREAMS)
    .bind(CHAPTERS)
    .bind(OLD_TIME)
    .execute(db.pool())
    .await
    .unwrap();
}

/// 插入一条尚未探测的本地源（status=pending、无可用流和时长），作为失败/并发用例起点。
async fn pending_source(db: &Db) {
    source_row(db, 1, "pending", "file", "[]", None).await;
}

/// 插入指定 id/状态/协议/结果的最小媒体源夹具，供候选筛选与并发场景复用。
async fn source_row(
    db: &Db,
    id: i64,
    status: &str,
    protocol: &str,
    metadata: &str,
    file_duration: Option<i64>,
) {
    let path = format!("/media/a{id}.mkv");
    sqlx::query(
        "INSERT INTO media_source (id,uuid,item_id,name,status,protocol,path,origin_path,\
         origin_mtime_ns,origin_size,file_size,container,metadata,chapters,file_duration,updated_at) \
         VALUES (?,?,7,?,?,?,?,?,10,20,20,'mkv',?,'[]',?,?)",
    )
    .bind(id)
    .bind(format!("u-{id}"))
    .bind(format!("a{id}.mkv"))
    .bind(status)
    .bind(protocol)
    .bind(&path)
    .bind(&path)
    .bind(metadata)
    .bind(file_duration)
    .bind(OLD_TIME)
    .execute(db.pool())
    .await
    .unwrap();
}

/// 失败或成功但信息为空的探测，在自动与 force 模式下都不得清空已有有效历史。
#[tokio::test]
async fn failed_or_empty_probe_keeps_usable_history() {
    let db = setup().await;
    good_source(&db).await;
    let snapshot = load_snapshot(&db).await;
    let failed = ProbeWrite {
        success: false,
        metadata: Some(r#"[{"stream_type":"Audio","codec":"aac"}]"#.into()),
        chapters: Some(r#"[{"Name":"终场"}]"#.into()),
        file_duration: Some(999),
        file_size: Some(999),
        container: Some("mp4".into()),
    };
    let empty_ok = ProbeWrite {
        success: true,
        metadata: Some("[]".into()),
        chapters: Some("[]".into()),
        ..ProbeWrite::default()
    };
    for mode in [ProbeMode::FillMissing, ProbeMode::Force] {
        for write in [&failed, &empty_ok] {
            assert_eq!(
                save(&db, &snapshot, write, mode).await,
                ProbeWriteOutcome::Unchanged,
                "{mode:?}"
            );
        }
    }
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "ok");
    assert_eq!(after.metadata.as_deref(), Some(STREAMS));
    assert_eq!(after.chapters.as_deref(), Some(CHAPTERS));
    assert_eq!(after.file_duration, Some(123));
    assert_eq!(after.file_size, Some(456));
    assert_eq!(after.container.as_deref(), Some("mkv"));
    assert_eq!(after.updated_at, OLD_TIME);
}

/// 手动 force 成功且新值非空时刷新对应旧字段；自动模式只补缺失，不覆盖旧结果。
#[tokio::test]
async fn force_success_replaces_existing_fields() {
    let db = setup().await;
    good_source(&db).await;
    let snapshot = load_snapshot(&db).await;
    let renewed = ProbeWrite {
        success: true,
        metadata: Some(r#"[{"stream_type":"Audio","codec":"aac"}]"#.into()),
        chapters: Some(r#"[{"Name":"终场"}]"#.into()),
        file_duration: Some(456),
        file_size: Some(999),
        container: Some("mp4".into()),
    };
    assert_eq!(
        save(&db, &snapshot, &renewed, ProbeMode::FillMissing).await,
        ProbeWriteOutcome::Unchanged
    );
    assert_eq!(
        save(&db, &snapshot, &renewed, ProbeMode::Force).await,
        ProbeWriteOutcome::Updated
    );
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "ok");
    assert_eq!(after.metadata, renewed.metadata);
    assert_eq!(after.chapters, renewed.chapters);
    assert_eq!(after.file_duration, Some(456));
    assert_eq!(after.file_size, Some(999));
    assert_eq!(after.container.as_deref(), Some("mp4"));
}

/// 成功探测只补缺失字段：旧流、大小、容器不被新值覆盖，缺失的章节与时长得到回填。
#[tokio::test]
async fn successful_probe_fills_only_missing_fields() {
    let db = setup().await;
    good_source(&db).await;
    exec(
        &db,
        "UPDATE media_source SET chapters=NULL, file_duration=NULL WHERE id=1",
    )
    .await;
    let snapshot = load_snapshot(&db).await;
    let fill = ProbeWrite {
        success: true,
        metadata: Some(r#"[{"stream_type":"Audio","codec":"aac"}]"#.into()),
        chapters: Some(CHAPTERS.into()),
        file_duration: Some(456),
        file_size: Some(999),
        container: Some("mp4".into()),
    };
    assert_eq!(
        save(&db, &snapshot, &fill, ProbeMode::FillMissing).await,
        ProbeWriteOutcome::Updated
    );
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "ok");
    assert_eq!(after.metadata.as_deref(), Some(STREAMS));
    assert_eq!(after.chapters.as_deref(), Some(CHAPTERS));
    assert_eq!(after.file_duration, Some(456));
    assert_eq!(after.file_size, Some(456));
    assert_eq!(after.container.as_deref(), Some("mkv"));
}

/// ffprobe 失败仍可补入缺失的正时长；pending 无论有无旧结果都落 failed 终态，不永久重试。
#[tokio::test]
async fn failed_probe_fills_native_duration_and_ends_pending() {
    for has_history in [false, true] {
        let db = setup().await;
        if has_history {
            good_source(&db).await;
            exec(&db, "UPDATE media_source SET status='pending' WHERE id=1").await;
        } else {
            pending_source(&db).await;
        }
        let snapshot = load_snapshot(&db).await;
        let failed = ProbeWrite {
            success: false,
            metadata: Some(STREAMS.into()),
            chapters: Some(CHAPTERS.into()),
            file_duration: Some(77),
            file_size: Some(999),
            container: Some("mp4".into()),
        };
        assert_eq!(
            save(&db, &snapshot, &failed, ProbeMode::FillMissing).await,
            ProbeWriteOutcome::Updated,
            "has_history={has_history}"
        );
        let after = load_snapshot(&db).await;
        assert_eq!(after.status, "failed", "has_history={has_history}");
        assert_eq!(
            after.file_duration,
            Some(if has_history { 123 } else { 77 }),
            "has_history={has_history}"
        );
        assert_eq!(
            after.metadata.as_deref(),
            Some(if has_history { STREAMS } else { "[]" }),
            "has_history={has_history}"
        );
        assert_eq!(
            after.chapters.as_deref(),
            Some(if has_history { CHAPTERS } else { "[]" }),
            "has_history={has_history}"
        );
        assert_eq!(
            after.file_size,
            Some(if has_history { 456 } else { 20 }),
            "has_history={has_history}"
        );
        assert_eq!(after.container.as_deref(), Some("mkv"));
        assert!(
            media_store::list_pending_file_source_ids(&db, 10)
                .await
                .unwrap()
                .is_empty(),
            "pending 失败后必须退出队列: has_history={has_history}"
        );
    }
}

/// 身份、状态、目标、origin 指纹或结果版本任一变化，旧快照的成功结果都必须被拒绝。
#[tokio::test]
async fn snapshot_guards_reject_replaced_target_origin_or_version() {
    for mutation in [
        "UPDATE media_source SET status='pending', path='/media/new.mkv', \
         origin_path='/media/new.mkv', origin_mtime_ns=99, origin_size=88, \
         metadata='[]', chapters=NULL, file_duration=NULL, \
         updated_at='2026-01-02T00:00:00.0000000Z' WHERE id=1",
        "UPDATE media_source SET path='/media/moved.mkv' WHERE id=1",
        "UPDATE media_source SET remote_path='/remote/x.mkv' WHERE id=1",
        "UPDATE media_source SET origin_path='/media/origin.mkv' WHERE id=1",
        "UPDATE media_source SET origin_mtime_ns=11 WHERE id=1",
        "UPDATE media_source SET origin_size=21 WHERE id=1",
        "UPDATE media_source SET protocol='url' WHERE id=1",
        "UPDATE media_source SET status='failed' WHERE id=1",
        "UPDATE media_source SET uuid='u-other' WHERE id=1",
        "UPDATE media_source SET item_id=8 WHERE id=1",
        "UPDATE media_source SET updated_at='2026-01-03T00:00:00.0000000Z' WHERE id=1",
    ] {
        let db = setup().await;
        pending_source(&db).await;
        let snapshot = load_snapshot(&db).await;
        exec(&db, mutation).await;
        assert_eq!(
            save(&db, &snapshot, &fill(), ProbeMode::FillMissing).await,
            ProbeWriteOutcome::Superseded,
            "{mutation}"
        );
        let after = load_snapshot(&db).await;
        assert_eq!(after.metadata.as_deref(), Some("[]"), "{mutation}");
        assert_eq!(after.file_duration, None, "{mutation}");
    }
}

/// pending 并发任务晚到或 force 的旧结果不能覆盖已经写入的新好结果。
#[tokio::test]
async fn stale_worker_cannot_overwrite_newer_good_result() {
    let db = setup().await;
    pending_source(&db).await;
    let snapshot = load_snapshot(&db).await;
    assert_eq!(
        save(&db, &snapshot, &fill(), ProbeMode::FillMissing).await,
        ProbeWriteOutcome::Updated
    );
    for mode in [ProbeMode::FillMissing, ProbeMode::Force] {
        for late in [
            ProbeWrite::default(),
            ProbeWrite {
                success: true,
                metadata: Some(r#"[{"stream_type":"Audio","codec":"aac"}]"#.into()),
                file_duration: Some(3),
                ..ProbeWrite::default()
            },
        ] {
            assert_eq!(
                save(&db, &snapshot, &late, mode).await,
                ProbeWriteOutcome::Superseded,
                "{mode:?}"
            );
        }
    }
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "ok");
    assert_eq!(after.metadata.as_deref(), Some(STREAMS));
    assert_eq!(after.file_duration, Some(321));
}

/// SQLite 写入被触发器拒绝时必须返回错误而非假装成功，且不得留下半写结果。
#[tokio::test]
async fn probe_write_errors_are_propagated() {
    let db = setup().await;
    pending_source(&db).await;
    let snapshot = load_snapshot(&db).await;
    exec(
        &db,
        "CREATE TRIGGER reject_probe BEFORE UPDATE ON media_source \
         BEGIN SELECT RAISE(ABORT, 'probe write denied'); END",
    )
    .await;
    let good = ProbeWrite {
        success: true,
        metadata: Some(STREAMS.into()),
        file_duration: Some(321),
        ..ProbeWrite::default()
    };
    assert!(
        media_store::save_probe_result(&db, &snapshot, &good, ProbeMode::FillMissing)
            .await
            .is_err()
    );
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "pending");
    assert_eq!(after.metadata.as_deref(), Some("[]"));
    assert_eq!(after.file_duration, None);
}

/// 手动默认只选缺流/时长的本地源，force 才纳入完整结果；远端源始终不在本地队列。
#[tokio::test]
async fn manual_selection_default_and_force() {
    let db = setup().await;
    good_source(&db).await;
    source_row(&db, 2, "pending", "file", "[]", None).await;
    source_row(&db, 3, "failed", "file", STREAMS, Some(123)).await;
    source_row(&db, 4, "ok", "url", "[]", None).await;
    assert_eq!(
        media_store::list_probe_source_ids(&db, false)
            .await
            .unwrap(),
        vec![2]
    );
    assert_eq!(
        media_store::list_probe_source_ids(&db, true).await.unwrap(),
        vec![1, 2, 3]
    );
}

/// Scanner 的 pending 入口同样走快照落库：本地目标缺失时无需 ffprobe 也会记为 failed。
#[tokio::test]
async fn pending_missing_local_target_is_marked_failed_via_scanner() {
    let db = Arc::new(setup().await);
    pending_source(db.as_ref()).await;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir
        .path()
        .join("missing.mkv")
        .to_string_lossy()
        .replace('\\', "/");
    sqlx::query("UPDATE media_source SET path=?, origin_path=? WHERE id=1")
        .bind(&missing)
        .bind(&missing)
        .execute(db.pool())
        .await
        .unwrap();
    let scanner = Scanner::new(db.clone(), String::new());
    let outcome = scanner
        .probe_pending_media_source(1, Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(outcome, ProbeOutcome::Missing);
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "failed");
    assert_eq!(after.metadata.as_deref(), Some("[]"));
}

/// 可选真机冒烟：用本机 ffmpeg 生成 1 秒 16x16 纯色 MP4，再由 Scanner 真实探测入库。
/// 工具不在 PATH 时直接跳过；不下载工具、不访问外网。
#[tokio::test]
async fn local_ffmpeg_probe_smoke() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("color.mp4");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=16x16:r=1:d=1",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(&video)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "ffmpeg 生成夹具失败: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let db = Arc::new(setup().await);
    pending_source(db.as_ref()).await;
    let path = video.to_string_lossy().replace('\\', "/");
    let meta = std::fs::metadata(&video).unwrap();
    let mtime = i64::try_from(
        meta.modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    sqlx::query(
        "UPDATE media_source SET path=?, origin_path=?, origin_mtime_ns=?, origin_size=?, \
         container=NULL, file_size=NULL, chapters=NULL WHERE id=1",
    )
    .bind(&path)
    .bind(&path)
    .bind(mtime)
    .bind(meta.len() as i64)
    .execute(db.pool())
    .await
    .unwrap();

    let scanner = Scanner::new(db.clone(), String::new());
    let outcome = scanner
        .probe_pending_media_source(1, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(outcome, ProbeOutcome::Updated);
    let after = load_snapshot(&db).await;
    assert_eq!(after.status, "ok");
    assert_eq!(after.file_duration, Some(1));
    assert_eq!(after.container.as_deref(), Some("mp4"));
    let streams: Vec<serde_json::Value> =
        serde_json::from_str(after.metadata.as_deref().unwrap()).unwrap();
    let video = streams
        .iter()
        .find(|stream| stream["stream_type"] == "Video")
        .expect("真实探测应写入视频流");
    assert_eq!(video["width"].as_i64(), Some(16));
    assert_eq!(video["height"].as_i64(), Some(16));
}

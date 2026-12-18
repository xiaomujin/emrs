//! 第 2 阶段来源刷新回归：本地同源重扫、原地替换、STRM 改链与旧库空来源回填。
//! 仅用真实 `Scanner::scan_path`、临时文件与临时 SQLite；Store 读取对外结果，SQL 只用于
//! 模拟已探测/旧库夹具和检查 status/origin 等内部持久字段，不访问外网。
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use emrs_core::config::StorageConfig;
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::db::Db;
use emrs_infra::scanner::{Scanner, normalize_canonical_path};
use emrs_infra::stores::{MediaSourceRow, item_store, media_store, user_data_store};

const USER: i64 = 1;
const STREAM: &str = r#"[{"stream_type":"Video","codec":"h264","width":1920,"height":1080}]"#;
const ORIGIN_SQL: &str =
    "SELECT status,origin_path,origin_mtime_ns,origin_size FROM media_source WHERE id=?";
const PROBE_SQL: &str = "UPDATE media_source SET status='ok',file_duration=?,metadata=? WHERE id=?";
const CLEAR_ORIGIN_SQL: &str =
    "UPDATE media_source SET origin_path=NULL,origin_mtime_ns=NULL,origin_size=NULL WHERE id=?";
/// 创建临时目录、迁移 SQLite，返回 (TempDir, Db, 库根)；TempDir 需存活到用例结束。
async fn setup() -> (tempfile::TempDir, Arc<Db>, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("origin.db");
    let path = file.to_string_lossy().replace('\\', "/");
    let dsn = format!("sqlite:{path}?mode=rwc");
    let cfg = StorageConfig {
        dsn,
        ..Default::default()
    };
    let db = Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    let lib = tmp.path().join("library");
    (tmp, Arc::new(db), lib)
}
/// 写入文件、创建父目录并把 mtime 固定到 `secs`，确保指纹变化可复现。
fn write_at(path: &Path, bytes: &[u8], secs: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    file.set_modified(time).unwrap();
}
/// 用真实 Scanner（无 TMDB key）扫描库根，并断言没有单文件错误。
async fn scan(db: &Arc<Db>, lib: &Path) {
    let scanner = Scanner::new(db.clone(), String::new());
    let stats = scanner.scan_path(lib).await.unwrap();
    assert_eq!(stats.errors, 0, "扫描不应有错误: {}", lib.display());
}
/// 通过公开电影列表按标题取得条目 id。
async fn movie(db: &Db, title: &str) -> i64 {
    let listed = item_store::query_items(
        db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Movie],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let found = listed.items.into_iter().find(|m| m.title == title);
    found.unwrap_or_else(|| panic!("未找到电影: {title}")).id
}
#[derive(sqlx::FromRow)]
struct Origin {
    status: String,
    origin_path: Option<String>,
    origin_mtime_ns: Option<i64>,
    origin_size: Option<i64>,
}
/// 通过公开 Store 取条目唯一媒体源，并读取该源的探测状态与来源指纹列。
async fn source(db: &Db, item: i64) -> (MediaSourceRow, Origin) {
    let mut rows = media_store::list_media_sources(db, item).await.unwrap();
    assert_eq!(rows.len(), 1, "条目应只有一个媒体源");
    let src = rows.remove(0);
    let q = sqlx::query_as(ORIGIN_SQL).bind(src.media_id.unwrap());
    let origin = q.fetch_one(db.pool()).await.unwrap();
    (src, origin)
}
/// 夹具：把媒体源模拟成 ffprobe 已验证（status=ok、有时长与流信息）。
async fn probe(db: &Db, id: i64, duration: i64) {
    let q = sqlx::query(PROBE_SQL);
    let q = q.bind(duration).bind(STREAM).bind(id);
    q.execute(db.pool()).await.unwrap();
}
/// 旧探测信息是否已清空（允许 NULL、空串或空 JSON 数组）。
fn cleared(value: Option<&str>) -> bool {
    value.is_none_or(|s| matches!(s.trim(), "" | "[]" | "null"))
}
/// 断言来源指纹为给定物理文件的规范路径、大小与 mtime 纳秒值。
fn assert_origin(o: &Origin, path: &Path) {
    let meta = fs::metadata(path).unwrap();
    let modified = meta.modified().unwrap();
    let elapsed = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    let canonical = normalize_canonical_path(&fs::canonicalize(path).unwrap());
    let mtime = i64::try_from(elapsed.as_nanos()).unwrap();
    assert_eq!(o.origin_path.as_deref(), Some(canonical.as_str()));
    assert_eq!(o.origin_size, Some(meta.len() as i64));
    assert_eq!(o.origin_mtime_ns, Some(mtime));
}
/// 取唯一媒体源并断言 UUID 与来源指纹均保留。
async fn checked_source(db: &Db, item: i64, uuid: &str, path: &Path) -> (MediaSourceRow, Origin) {
    let (src, o) = source(db, item).await;
    assert_eq!(src.uuid.as_deref(), Some(uuid), "媒体源 UUID 应保留");
    assert_origin(&o, path);
    (src, o)
}
/// 断言重扫后仍只有原条目，且标题能定位到同一 item_id。
async fn assert_reused(db: &Db, title: &str, item: i64) {
    let listed = item_store::query_items(
        db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Movie],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(listed.total, 1, "重扫不应新增条目");
    assert_eq!(movie(db, title).await, item, "重扫应复用条目");
}
/// 本地源不变重扫保留已探测信息；同路径替换后指纹更新、复位 pending 并清旧探测信息。
#[tokio::test]
async fn local_replace_refreshes_fingerprint_and_probe() {
    let (_tmp, db, lib) = setup().await;
    let path = lib.join("Movies/Refresh (2021).mkv");
    write_at(&path, b"first cut", 1_700_000_000);
    scan(&db, &lib).await;
    let item = movie(&db, "Refresh").await;
    let (src, _) = source(&db, item).await;
    let (id, uuid) = (src.media_id.unwrap(), src.uuid.unwrap());
    probe(&db, id, 4321).await;
    let call = user_data_store::toggle_favorite(&db, USER, item, true);
    call.await.unwrap();
    scan(&db, &lib).await;
    let (src, o) = source(&db, item).await;
    assert_eq!((o.status.as_str(), src.file_second), ("ok", Some(4321)));
    assert!(src.file_metadata.unwrap_or_default().contains("h264"));
    let bytes = b"replacement with different length";
    write_at(&path, bytes, 1_700_000_123);
    scan(&db, &lib).await;
    assert_reused(&db, "Refresh", item).await;
    let call = item_store::get_item(&db, item, USER);
    let got = call.await.unwrap().unwrap();
    assert_eq!(got.is_favorite, 1, "收藏应保留");
    let (src, o) = source(&db, item).await;
    assert_eq!((o.status.as_str(), src.file_second), ("pending", None));
    assert!(cleared(src.file_metadata.as_deref()));
    assert_eq!(src.file_size, Some(bytes.len() as i64), "文件大小应更新");
    assert_eq!(src.uuid.as_deref(), Some(uuid.as_str()));
    assert_origin(&o, &path);
}
/// STRM 源文件仍在、仅改目标 URL：复用条目与源 UUID，单源、目标更新且旧探测信息清空。
#[tokio::test]
async fn strm_url_change_reuses_identity_and_clears_probe() {
    let (_tmp, db, lib) = setup().await;
    let strm = lib.join("Movies/Remote (2022).strm");
    write_at(&strm, b"https://cdn.invalid/old.mp4\n", 1_700_000_200);
    scan(&db, &lib).await;
    let item = movie(&db, "Remote").await;
    let (src, _) = source(&db, item).await;
    let (id, uuid) = (src.media_id.unwrap(), src.uuid.unwrap());
    assert_eq!(src.path_url.as_deref(), Some("https://cdn.invalid/old.mp4"));
    probe(&db, id, 6789).await;
    let url = "https://cdn.invalid/new/longer-target.mp4";
    write_at(&strm, format!("{url}\n").as_bytes(), 1_700_000_345);
    scan(&db, &lib).await;
    assert_reused(&db, "Remote", item).await;
    let (src, _) = checked_source(&db, item, &uuid, &strm).await;
    assert_eq!(src.path_url.as_deref(), Some(url), "目标应更新");
    assert_eq!(src.file_second, None, "旧时长应清除");
    assert!(cleared(src.file_metadata.as_deref()));
}
/// 已升级旧库的空来源指纹源在目标不变时，真实重扫补齐来源且保留 UUID 与已验证探测信息。
#[tokio::test]
async fn legacy_null_origin_is_backfilled_keeping_uuid_and_probe() {
    let (_tmp, db, lib) = setup().await;
    let strm = lib.join("Movies/Legacy (2019).strm");
    let url = "https://cdn.invalid/legacy.mp4";
    write_at(&strm, format!("{url}\n").as_bytes(), 1_700_000_400);
    scan(&db, &lib).await;
    let item = movie(&db, "Legacy").await;
    let (src, _) = source(&db, item).await;
    let (id, uuid) = (src.media_id.unwrap(), src.uuid.unwrap());
    probe(&db, id, 5400).await;
    let clear = sqlx::query(CLEAR_ORIGIN_SQL).bind(id);
    clear.execute(db.pool()).await.unwrap();
    scan(&db, &lib).await;
    assert_reused(&db, "Legacy", item).await;
    let (src, o) = checked_source(&db, item, &uuid, &strm).await;
    assert_eq!(src.path_url.as_deref(), Some(url));
    assert_eq!((o.status.as_str(), src.file_second), ("ok", Some(5400)));
    assert!(src.file_metadata.unwrap_or_default().contains("h264"));
}

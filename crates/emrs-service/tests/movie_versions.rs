//! 第 2 阶段多版本回归：翻拍电影分开、同片多版本与同集多版本共存，重扫保留用户数据与源身份。
//!
//! 使用真实 `Scanner` 扫描临时文件、临时 SQLite 与公开的 `item_store`/`media_store`/
//! `user_data_store` 接口，
//! 不访问外网；先以失败用例记录当前业务缺陷，供后续实现转绿。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emrs_core::config::StorageConfig;
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::db::Db;
use emrs_infra::scanner::Scanner;
use emrs_infra::stores::{ItemRow, item_store, media_store, user_data_store};

/// 测试用户 id。
const USER: i64 = 1;

/// 创建临时目录、迁移 SQLite，返回 (TempDir, Db, 库根)；TempDir 需存活到用例结束。
async fn setup(db_name: &str) -> (tempfile::TempDir, Arc<Db>, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(db_name);
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );
    let cfg = StorageConfig {
        dsn,
        max_connections: 2,
    };
    let db = Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    let library = tmp.path().join("library");
    (tmp, Arc::new(db), library)
}

/// 写入小体积真实媒体夹具（自动创建父目录）。
fn write_file(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"video").unwrap();
}

/// 用真实 Scanner（无 TMDB key）扫描临时库根，并断言无单文件错误。
async fn scan(db: &Arc<Db>, library: &Path) {
    let scanner = Scanner::new(db.clone(), String::new());
    let stats = scanner.scan_path(library).await.unwrap();
    assert_eq!(stats.errors, 0, "扫描不应有错误: {}", library.display());
}

/// 断言来源文件名集合，返回「来源文件名 → 媒体源 uuid」映射（不依赖返回顺序）。
async fn expect_sources(db: &Db, item_id: i64, expected: &[&str]) -> BTreeMap<String, String> {
    let sources = media_store::list_media_sources(db, item_id).await.unwrap();
    assert_eq!(
        sources.len(),
        expected.len(),
        "媒体源原始行数应与预期一致，避免同名路径被 map 去重掩盖"
    );
    let map: BTreeMap<String, String> = sources
        .into_iter()
        .map(|s| {
            let path = s.path_url.unwrap_or_default();
            let name = path.rsplit(['/', '\\']).next().unwrap_or("").to_string();
            (name, s.uuid.expect("媒体源应有 uuid"))
        })
        .collect();
    assert_eq!(map.keys().map(String::as_str).collect::<Vec<_>>(), expected);
    map
}

/// 通过公开用户数据 store 写入收藏与播放进度。
async fn save_user_state(db: &Db, item_id: i64, play_ms: i64) {
    user_data_store::toggle_favorite(db, USER, item_id, true)
        .await
        .unwrap();
    user_data_store::upsert_progress(db, USER, item_id, play_ms, false)
        .await
        .unwrap();
}

/// 通过公开 Store 取唯一的剧集条目（Series → Season → Episodes）。
async fn only_episode(db: &Db) -> ItemRow {
    let series = item_store::query_items(
        db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Series],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(series.total, 1, "应只有一部剧");
    let series_id = series.items[0].id;
    let seasons = item_store::list_seasons(db, series_id).await.unwrap();
    assert_eq!(seasons.len(), 1, "应只有一个季");
    let season_id = seasons[0].id;
    let episodes = item_store::list_episodes(db, season_id, USER)
        .await
        .unwrap();
    assert_eq!(episodes.len(), 1, "同季同集的不同版本应属于同一个剧集条目");
    episodes.into_iter().next().unwrap()
}

/// 回归 1：同名片名不同年份的翻拍片是两部独立电影，片名、年份与源文件一一对应。
#[tokio::test]
async fn remakes_with_different_years_stay_separate() {
    let (_tmp, db, library) = setup("remake.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Remake (1990).mkv"));
    write_file(&movies.join("Remake (2020).mkv"));
    scan(&db, &library).await;

    let list = item_store::query_items(
        &db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Movie],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(list.total, 2, "同名不同年份应保留两部独立电影");
    let by_year: BTreeMap<i64, &ItemRow> = list
        .items
        .iter()
        .filter_map(|m| m.production_year.map(|y| (y, m)))
        .collect();
    assert_eq!(by_year.len(), 2, "片名年份应从文件名解析并区分翻拍片");
    assert!(
        by_year.contains_key(&1990) && by_year.contains_key(&2020),
        "年份应解析为 1990 与 2020"
    );
    for (year, file) in [(1990, "Remake (1990).mkv"), (2020, "Remake (2020).mkv")] {
        let movie = by_year.get(&year).unwrap();
        assert_eq!(movie.title, "Remake", "片名应剥离年份");
        expect_sources(&db, movie.id, &[file]).await;
    }
}

/// 回归 2：同目录 1080p/2160p 是同一电影的两个源；收藏、进度与源 uuid 重扫后保留。
#[tokio::test]
async fn movie_versions_share_item_and_survive_rescan() {
    let (_tmp, db, library) = setup("movie_versions.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Feature (2022).1080p.mkv"));
    write_file(&movies.join("Feature (2022).2160p.mkv"));
    scan(&db, &library).await;

    let list = item_store::query_items(
        &db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Movie],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(list.total, 1, "同片名同年份的两个版本应归为同一部电影");
    let movie = &list.items[0];
    assert_eq!(movie.title, "Feature");
    let production_year = movie.production_year;
    let movie_id = movie.id;
    let files = ["Feature (2022).1080p.mkv", "Feature (2022).2160p.mkv"];
    let first = expect_sources(&db, movie_id, &files).await;
    assert_eq!(production_year, Some(2022), "年份应从文件名解析");

    save_user_state(&db, movie_id, 90_000).await;
    scan(&db, &library).await;

    let after = item_store::query_items(
        &db,
        &ItemQuery {
            user_id: USER,
            item_types: vec![ItemType::Movie],
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(after.total, 1, "重扫不应产生重复电影条目");
    assert_eq!(after.items[0].id, movie_id, "重扫应复用同一电影条目");
    let again = expect_sources(&db, movie_id, &files).await;
    assert_eq!(again, first, "源 uuid 重扫应稳定");
    let item = item_store::get_item(&db, movie_id, USER).await.unwrap();
    let item = item.unwrap();
    assert_eq!(item.is_favorite, 1, "收藏应保留");
    assert_eq!(item.play_ms, 90_000, "播放进度应保留");
}

/// 回归 3：同剧同季同集不同版本同属一集的两个源；收藏、进度与源 uuid 重扫后保留。
#[tokio::test]
async fn episode_versions_share_item_and_survive_rescan() {
    let (_tmp, db, library) = setup("episode_versions.db").await;
    let season = library.join("Shows").join("Show Name").join("Season 01");
    write_file(&season.join("Show Name - S01E01.1080p.mkv"));
    write_file(&season.join("Show Name - S01E01.2160p.mkv"));
    scan(&db, &library).await;

    let episode = only_episode(&db).await;
    assert_eq!(episode.season_number, Some(1));
    assert_eq!(episode.episode_number, Some(1));
    let episode_id = episode.id;
    let files = [
        "Show Name - S01E01.1080p.mkv",
        "Show Name - S01E01.2160p.mkv",
    ];
    let first = expect_sources(&db, episode_id, &files).await;

    save_user_state(&db, episode_id, 45_000).await;
    scan(&db, &library).await;

    let after = only_episode(&db).await;
    assert_eq!(after.id, episode_id, "重扫应复用同一剧集条目");
    let again = expect_sources(&db, episode_id, &files).await;
    assert_eq!(again, first, "源 uuid 重扫应稳定");
    let item = item_store::get_episode(&db, episode_id, USER).await;
    let item = item.unwrap().unwrap();
    assert_eq!(item.is_favorite, 1, "收藏应保留");
    assert_eq!(item.play_ms, 45_000, "播放进度应保留");
}

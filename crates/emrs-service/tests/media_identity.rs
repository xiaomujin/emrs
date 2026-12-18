//! 第 2 阶段媒体身份补充回归：目录隔离、同 Provider 复用、相同播放目标的不同来源并存。
//! 只使用真实 `Scanner` 扫描临时文件与临时 SQLite，不访问外网。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emrs_core::config::StorageConfig;
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::db::Db;
use emrs_infra::scanner::Scanner;
use emrs_infra::stores::{item_store, media_store};

/// 测试用户 id。
const USER: i64 = 1;

/// 创建临时目录、迁移 SQLite，返回 (TempDir, Db, 库根)。
async fn setup(db_name: &str) -> (tempfile::TempDir, Arc<Db>, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join(db_name);
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        file.to_string_lossy().replace('\\', "/")
    );
    let db = Db::connect(&StorageConfig {
        dsn,
        max_connections: 2,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let library = tmp.path().join("library");
    (tmp, Arc::new(db), library)
}

/// 写入小体积真实夹具（自动创建父目录）。
fn write_file(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// 用真实 Scanner（无 TMDB key）扫描临时库根，并断言无单文件错误。
async fn scan(db: &Arc<Db>, library: &Path) {
    let scanner = Scanner::new(db.clone(), String::new());
    let stats = scanner.scan_path(library).await.unwrap();
    assert_eq!(stats.errors, 0, "扫描不应有错误: {}", library.display());
}

/// 取条目全部媒体源文件名（按路径最后一段）。
fn source_names(sources: &[emrs_infra::stores::MediaSourceRow]) -> Vec<String> {
    let mut names: Vec<String> = sources
        .iter()
        .map(|s| {
            s.path_url
                .as_deref()
                .unwrap_or_default()
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    names.sort();
    names
}

/// 同名同年份但在不同目录的两个文件应各自成片，不能只凭 title+year 跨目录合并。
#[tokio::test]
async fn same_title_year_in_different_directories_stay_separate() {
    let (_tmp, db, library) = setup("identity_dirs.db").await;
    write_file(&library.join("Movies A/Recap (2020).mkv"), b"a");
    write_file(&library.join("Movies B/Recap (2020).mkv"), b"b");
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
    assert_eq!(list.total, 2, "不同目录的同名同年份电影不得合并");
    for movie in &list.items {
        assert_eq!(movie.production_year, Some(2020));
        let sources = media_store::list_media_sources(&db, movie.id)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1, "每部电影应只有自己目录下的一个来源");
    }
    let mut all_names: Vec<String> = Vec::new();
    for movie in &list.items {
        let sources = media_store::list_media_sources(&db, movie.id)
            .await
            .unwrap();
        all_names.extend(source_names(&sources));
    }
    all_names.sort();
    assert_eq!(
        all_names,
        ["Recap (2020).mkv", "Recap (2020).mkv"],
        "两份同名来源都要保留"
    );
}

/// 不同目录但同库 TMDB Provider 相同（标题/年份不同）应复用同一条目并追加来源。
#[tokio::test]
async fn same_provider_reuses_movie_across_directories() {
    let (_tmp, db, library) = setup("identity_provider.db").await;
    write_file(
        &library.join("Movies A/Provider Film (2020) [tmdb=424242].mkv"),
        b"a",
    );
    write_file(
        &library.join("Movies B/Alternate Name (2021) [tmdb=424242].mkv"),
        b"b",
    );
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
    assert_eq!(list.total, 1, "同库同 TMDB 的两份文件应共用一个电影条目");
    let movie_id = list.items[0].id;
    let sources = media_store::list_media_sources(&db, movie_id)
        .await
        .unwrap();
    assert_eq!(sources.len(), 2, "两个来源都应追加保留");
    let uuid_set: std::collections::BTreeSet<&str> =
        sources.iter().filter_map(|s| s.uuid.as_deref()).collect();
    assert_eq!(uuid_set.len(), 2, "两个来源应有各自不同的 uuid");
    assert_eq!(
        source_names(&sources),
        [
            "Alternate Name (2021) [tmdb=424242].mkv",
            "Provider Film (2020) [tmdb=424242].mkv"
        ]
    );
}

/// 同一播放目标 URL 的两个不同 `.strm` 来源不得互相覆盖；重扫后仍各是一条且 uuid 稳定。
#[tokio::test]
async fn same_playback_target_keeps_distinct_origins() {
    let (_tmp, db, library) = setup("identity_target.db").await;
    let movies = library.join("Movies");
    let url = "https://cdn.invalid/shared.mp4";
    let content = format!("{url}\n");
    write_file(
        &movies.join("Mirror One (2020) [tmdb=515151].strm"),
        content.as_bytes(),
    );
    write_file(
        &movies.join("Mirror Two (2020) [tmdb=515151].strm"),
        content.as_bytes(),
    );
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
    assert_eq!(list.total, 1, "同 Provider 的两个 STRM 应归为一部电影");
    let movie_id = list.items[0].id;
    let first = media_store::list_media_sources(&db, movie_id)
        .await
        .unwrap();
    assert_eq!(
        first.len(),
        2,
        "目标相同但 origin_path 不同的两个来源都要保留"
    );
    let uuids_first: std::collections::BTreeSet<String> =
        first.iter().filter_map(|s| s.uuid.clone()).collect();
    assert_eq!(uuids_first.len(), 2, "两个来源应有不同 uuid");
    for src in &first {
        assert_eq!(
            src.path_url.as_deref(),
            Some(url),
            "两者播放目标应为同一 URL"
        );
        assert_eq!(src.path_type.as_deref(), Some("url"));
    }

    scan(&db, &library).await;
    let after = media_store::list_media_sources(&db, movie_id)
        .await
        .unwrap();
    assert_eq!(after.len(), 2, "重扫不得把同目标的另一个来源覆盖掉");
    let uuids_after: std::collections::BTreeSet<String> =
        after.iter().filter_map(|s| s.uuid.clone()).collect();
    assert_eq!(uuids_after, uuids_first, "两个来源的 uuid 重扫后都应稳定");
}

/// 先扫子目录同名影片，再把同名同年份影片加到父目录：严格同目录才可复用，二者必须分开。
#[tokio::test]
async fn parent_movie_stays_separate_from_same_title_in_subdirectory() {
    let (_tmp, db, library) = setup("identity_parent.db").await;
    write_file(&library.join("Archive/Recap (2020).mkv"), b"sub");
    scan(&db, &library).await;
    assert_eq!(
        item_store::query_items(
            &db,
            &ItemQuery {
                user_id: USER,
                item_types: vec![ItemType::Movie],
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .total,
        1
    );

    write_file(&library.join("Recap (2020).mkv"), b"root");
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
    assert_eq!(list.total, 2, "父目录的新片不得复用子目录同名影片的条目");
    let mut paths = Vec::new();
    for movie in &list.items {
        let sources = media_store::list_media_sources(&db, movie.id)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1, "两部电影应各有一个来源");
        paths.push(sources[0].path_url.clone().unwrap_or_default());
    }
    paths.sort();
    assert!(
        paths[0].replace('\\', "/").contains("/Archive/"),
        "应保留子目录来源: {paths:?}"
    );
    assert!(
        !paths[1].replace('\\', "/").contains("/Archive/"),
        "父目录来源应独立成条: {paths:?}"
    );
}

/// 同目录同标题同年份但显式不同 TMDB id：强身份冲突，不得按标题/年份合并。
#[tokio::test]
async fn same_dir_conflicting_tmdb_ids_stay_separate() {
    let (_tmp, db, library) = setup("identity_tmdb_conflict.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Conflict (2020) [tmdb=700001].mkv"), b"one");
    write_file(&movies.join("Conflict (2020) [tmdb=700002].mkv"), b"two");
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
    assert_eq!(list.total, 2, "显式不同 TMDB 的同名同年份电影不得合并");
    for movie in &list.items {
        let sources = media_store::list_media_sources(&db, movie.id)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1, "冲突的每个 TMDB 应各自一条电影");
    }

    write_file(
        &library.join("Elsewhere/Another Cut (2021) [tmdb=700002].mkv"),
        b"three",
    );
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
    assert_eq!(after.total, 2, "provider 一致后只能复用对应条目");
    let mut counts = Vec::new();
    for movie in &after.items {
        counts.push(
            media_store::list_media_sources(&db, movie.id)
                .await
                .unwrap()
                .len(),
        );
    }
    counts.sort_unstable();
    assert_eq!(
        counts,
        [1, 2],
        "同 Provider 可跨目录追加，但仍不与冲突条目合并"
    );
}

/// 年份未知时标题弱匹配也不能绕过显式冲突的 TMDB id。
#[tokio::test]
async fn unknown_year_does_not_bypass_tmdb_conflict() {
    let (_tmp, db, library) = setup("identity_unknown_year.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Conflict [tmdb=710001].mkv"), b"one");
    write_file(&movies.join("Conflict [tmdb=710002].mkv"), b"two");
    scan(&db, &library).await;

    assert_eq!(
        item_store::query_items(
            &db,
            &ItemQuery {
                user_id: USER,
                item_types: vec![ItemType::Movie],
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .total,
        2,
        "未知年份下不同 TMDB 仍必须分开"
    );
}

/// Part1/Part2 是片名的一部分，不得当扩展名/版本后缀剥掉后误合并。
#[tokio::test]
async fn part_suffixes_are_not_stripped_as_extensions() {
    let (_tmp, db, library) = setup("identity_parts.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Film.Part1.mkv"), b"one");
    write_file(&movies.join("Film.Part2.mkv"), b"two");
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
    assert_eq!(list.total, 2, "Film.Part1 与 Film.Part2 是两部不同影片");
    for movie in &list.items {
        let sources = media_store::list_media_sources(&db, movie.id)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1);
    }
}

/// 已确认的导演剪辑版本后缀仍应剥掉，与普通版共用同一部电影。
#[tokio::test]
async fn directors_cut_and_plain_version_still_share_movie() {
    let (_tmp, db, library) = setup("identity_directors_cut.db").await;
    let movies = library.join("Movies");
    write_file(&movies.join("Feature (2022) Director's Cut.mkv"), b"cut");
    write_file(&movies.join("Feature (2022).mkv"), b"plain");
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
    assert_eq!(list.total, 1, "导演剪辑版与普通版应归为同一部电影");
    let sources = media_store::list_media_sources(&db, list.items[0].id)
        .await
        .unwrap();
    assert_eq!(sources.len(), 2, "两个版本都应保留");
}

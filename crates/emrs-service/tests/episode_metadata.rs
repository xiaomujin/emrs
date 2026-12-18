//! 第 4 阶段元数据回归：合并集虚拟占位、重扫标题优先级、虚拟转实体及新增集刷新。
//!
//! 只用真实 `Scanner::scan_path`、公开 Store、临时文件与临时 SQLite；不访问外网。
//! 为模拟刮削结果与旧库虚拟行，仅在本文件用夹具 SQL 设置状态/标题/虚拟标记。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emrs_core::config::StorageConfig;
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::scanner::Scanner;
use emrs_infra::stores::scrape_store::{self, MovieScrapeUpdate, TmdbIdKind};
use emrs_infra::stores::{ItemRow, ItemsStore};
use emrs_service::importer::stages::ScrapeStage;

const USER: i64 = 1;

/// 创建隔离的临时目录、SQLite 数据库与媒体库根目录。
async fn setup(prefix: &str) -> (PathBuf, Arc<Db>, PathBuf) {
    let dir = emrs_infra::test_support::temp_dir(prefix);
    let _ = fs::remove_dir_all(&dir);
    let lib = dir.join("library");
    fs::create_dir_all(&lib).unwrap();
    let file = dir.join("meta.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        file.to_string_lossy().replace('\\', "/")
    );
    let db = Db::connect(&StorageConfig {
        dsn,
        max_connections: 4,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    (dir, Arc::new(db), lib)
}

/// 写入测试媒体文件（自动创建父目录）。
fn write_file(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// 用无 TMDB key 的真实 Scanner 扫描媒体库根，并断言没有单文件错误。
async fn scan(db: &Arc<Db>, lib: &Path) {
    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(lib)
        .await
        .unwrap();
    assert_eq!(stats.errors, 0, "扫描不应出现单文件错误");
}

/// 通过公开 Store 取得唯一的剧集、唯一季。
async fn tree(db: &Db) -> (ItemRow, ItemRow) {
    let series = ItemsStore::list_series(db, USER, 50, 0).await.unwrap();
    assert_eq!(series.items.len(), 1, "应只有一个剧集");
    let series = series.items.into_iter().next().unwrap();
    let seasons = ItemsStore::list_seasons(db, series.id).await.unwrap();
    assert_eq!(seasons.len(), 1, "应只有一个季");
    (series, seasons.into_iter().next().unwrap())
}

/// 通过公开 Store 按集号升序取该季全部集。
async fn episodes(db: &Db) -> Vec<ItemRow> {
    let (_, season) = tree(db).await;
    let mut eps = ItemsStore::list_episodes(db, season.id, USER)
        .await
        .unwrap();
    eps.sort_by_key(|e| e.episode_number);
    eps
}

/// 读取条目的刮削状态与尝试次数（Store 行不暴露这两列）。
async fn scrape_state(db: &Db, id: i64) -> (String, i64) {
    sqlx::query_as("SELECT scrape_status, scrape_attempts FROM item WHERE id = ?")
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// 合并集 E03-E04：尾号集要建带 library_id 的虚拟占位集；重扫幂等；
/// 之后出现真实 E04 文件时复用并实体化同一行，不重复、不丢库归属。
#[tokio::test]
async fn merged_episode_range_is_virtual_library_scoped_and_idempotent() {
    let (_dir, db, lib) = setup("meta-merge").await;
    let season = lib.join("Show").join("Season 1");
    write_file(&season.join("Show S01E03-E04.mkv"), b"merged");

    scan(&db, &lib).await;
    let first = episodes(&db).await;
    let numbers: Vec<_> = first.iter().map(|e| e.episode_number).collect();
    assert_eq!(
        numbers,
        vec![Some(3), Some(4)],
        "合并文件应产出 E03 真实集与 E04 占位集"
    );
    let (real, virt) = (&first[0], &first[1]);
    assert_eq!(real.is_virtual, 0);
    assert_eq!(virt.is_virtual, 1, "尾号集应为虚拟占位");
    let lib_id = real.library_id.expect("真实集应有 library_id");
    assert_eq!(
        virt.library_id,
        Some(lib_id),
        "虚拟占位集必须写入所属 library_id"
    );
    assert_eq!(scrape_state(&db, virt.id).await.0, "scraped");
    let virt_id = virt.id;

    scan(&db, &lib).await;
    let rescanned = episodes(&db).await;
    assert_eq!(rescanned.len(), 2, "重扫不得重复创建虚拟占位集");
    assert_eq!(rescanned[1].id, virt_id, "重扫不得替换已有虚拟集");
    assert_eq!(
        rescanned[1].library_id,
        Some(lib_id),
        "重扫后虚拟集库归属保持"
    );

    // 真实 E04 文件出现后，应实体化原虚拟行（保留 id 与库归属）并挂上媒体源。
    write_file(&season.join("Show S01E04.mkv"), b"real");
    scan(&db, &lib).await;
    let after = episodes(&db).await;
    assert_eq!(after.len(), 2, "实体化不得新增重复集");
    let e4 = &after[1];
    assert_eq!(e4.id, virt_id, "真实文件应复用原虚拟行 id");
    assert_eq!(e4.is_virtual, 0, "真实文件命中后应转为实体集");
    assert_eq!(e4.library_id, Some(lib_id));
    let sources = ItemsStore::list_media_sources(&db, e4.id).await.unwrap();
    assert_eq!(sources.len(), 1, "实体化后应挂唯一媒体源");
}

/// 合并集占位不得覆盖同季已存在的真实尾号集及其媒体源。
#[tokio::test]
async fn merged_episode_placeholder_never_overwrites_real_episode() {
    let (_dir, db, lib) = setup("meta-merge-real").await;
    let season = lib.join("Show").join("Season 1");
    write_file(&season.join("Show S01E04.mkv"), b"real e04");
    write_file(&season.join("Show S01E03-E04.mkv"), b"merged");

    scan(&db, &lib).await;
    let eps = episodes(&db).await;
    assert_eq!(eps.len(), 2, "已有真实 E04 时不得再建虚拟重复行");
    let e4 = eps.iter().find(|e| e.episode_number == Some(4)).unwrap();
    assert_eq!(e4.is_virtual, 0, "已有真实集必须保持实体状态");
    let sources = ItemsStore::list_media_sources(&db, e4.id).await.unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(
        sources[0].name.as_deref(),
        Some("Show S01E04.mkv"),
        "真实集的媒体源不得被合并占位改写"
    );
}

/// 已有真实集无 NFO 重扫不得用文件名标题覆盖已刮削标题/简介；本地 NFO 明确存在时优先。
#[tokio::test]
async fn rescan_keeps_scraped_episode_title_unless_local_nfo_exists() {
    let (_dir, db, lib) = setup("meta-title").await;
    let season = lib.join("Show").join("Season 1");
    write_file(&season.join("Show S01E01.mkv"), b"episode");

    scan(&db, &lib).await;
    let ep = episodes(&db).await.remove(0);
    sqlx::query("UPDATE item SET title = 'TMDB 单集标题', description = 'TMDB 简介', scrape_status = 'scraped' WHERE id = ?")
        .bind(ep.id)
        .execute(db.pool())
        .await
        .unwrap();

    scan(&db, &lib).await;
    let kept = ItemsStore::get_episode(&db, ep.id, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.title, "TMDB 单集标题", "无 NFO 重扫不得覆盖已刮削标题");
    assert_eq!(
        kept.description.as_deref(),
        Some("TMDB 简介"),
        "重扫不得清空已刮削简介"
    );

    write_file(
        &season.join("Show S01E01.nfo"),
        "<episodedetails><title>本地 NFO 标题</title><plot>NFO 简介</plot></episodedetails>"
            .as_bytes(),
    );
    scan(&db, &lib).await;
    let nfo = ItemsStore::get_episode(&db, ep.id, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(nfo.title, "本地 NFO 标题", "明确本地 NFO 标题应优先");
    assert_eq!(
        nfo.description.as_deref(),
        Some("NFO 简介"),
        "明确本地 NFO 简介应优先"
    );
}

/// 虚拟集转实体保留 TMDB 标题/元数据（无 NFO），有本地 NFO 时按 NFO 优先。
#[tokio::test]
async fn virtual_episode_materializes_keeping_metadata_unless_nfo() {
    let (_dir, db, lib) = setup("meta-virtual").await;
    let season = lib.join("Show").join("Season 1");
    write_file(&season.join("Show S01E01.mkv"), b"episode");
    scan(&db, &lib).await;
    let (series, season_row) = tree(&db).await;
    let lib_id = series.library_id.expect("剧集应有 library_id");

    // 模拟 TMDB 已生成的虚拟集（带完整元数据与 scraped 状态）。
    for (ep_num, title) in [(2, "TMDB E02"), (3, "TMDB E03")] {
        sqlx::query(
            "INSERT INTO item (type, parent_id, library_id, scrape_status, title, description, \
             season_number, episode_number, is_virtual) \
             VALUES ('episode', ?, ?, 'scraped', ?, 'TMDB 简介', 1, ?, 1)",
        )
        .bind(season_row.id)
        .bind(lib_id)
        .bind(title)
        .bind(ep_num)
        .execute(db.pool())
        .await
        .unwrap();
    }
    let virtual_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM item WHERE is_virtual = 1 ORDER BY episode_number")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(virtual_ids.len(), 2);

    write_file(&season.join("Show S01E02.mkv"), b"real e02");
    scan(&db, &lib).await;
    let e2 = ItemsStore::get_episode(&db, virtual_ids[0], USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e2.is_virtual, 0, "本地文件命中虚拟集后应实体化");
    assert_eq!(e2.title, "TMDB E02", "无 NFO 时实体化应保留既有 TMDB 标题");
    assert_eq!(
        e2.description.as_deref(),
        Some("TMDB 简介"),
        "实体化应保留既有 TMDB 元数据"
    );
    assert_eq!(scrape_state(&db, e2.id).await.0, "scraped");
    assert_eq!(
        ItemsStore::list_media_sources(&db, e2.id)
            .await
            .unwrap()
            .len(),
        1
    );

    write_file(&season.join("Show S01E03.mkv"), b"real e03");
    write_file(
        &season.join("Show S01E03.nfo"),
        "<episodedetails><title>NFO E03</title><plot>NFO 简介</plot></episodedetails>".as_bytes(),
    );
    scan(&db, &lib).await;
    let e3 = ItemsStore::get_episode(&db, virtual_ids[1], USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e3.is_virtual, 0);
    assert_eq!(
        e3.title, "NFO E03",
        "有明确本地 NFO 时实体化应按 NFO 标题优先"
    );
    assert_eq!(
        e3.description.as_deref(),
        Some("NFO 简介"),
        "本地 NFO 简介优先"
    );
}

/// 已刮削剧集新增真实集：仅重排该剧一次必要刷新，不重置既有子项状态/标题；
/// 无新集重扫不得再次排刮削。
#[tokio::test]
async fn new_real_episode_queues_one_series_refresh_without_full_reset() {
    let (_dir, db, lib) = setup("meta-refresh").await;
    let season = lib.join("Show").join("Season 1");
    write_file(&season.join("Show S01E01.mkv"), b"e01");
    scan(&db, &lib).await;
    let (series, _) = tree(&db).await;
    let e1 = episodes(&db).await.remove(0);
    sqlx::query(
        "UPDATE item SET tmdb_id = '1399', title = 'TMDB Show', scrape_status = 'scraped' WHERE id = ?",
    )
    .bind(series.id)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE item SET title = 'TMDB E01', scrape_status = 'scraped' WHERE id = ?")
        .bind(e1.id)
        .execute(db.pool())
        .await
        .unwrap();

    write_file(&season.join("Show S01E02.mkv"), b"e02");
    scan(&db, &lib).await;
    let (after_series, _) = tree(&db).await;
    assert_eq!(after_series.id, series.id, "新增集不得重建剧集");
    assert_eq!(
        after_series.title, "TMDB Show",
        "新增集刷新不得清空剧集已刮削标题"
    );
    assert_eq!(
        scrape_state(&db, series.id).await,
        ("pending".to_string(), 0),
        "新增真实集应把已刮削剧集排入一次必要刷新"
    );
    let eps = episodes(&db).await;
    assert_eq!(eps.len(), 2, "新增一集后应有两集");
    let old = ItemsStore::get_episode(&db, e1.id, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.title, "TMDB E01", "既有集标题不得被新集刷新重置");
    assert_eq!(
        scrape_state(&db, e1.id).await,
        ("scraped".to_string(), 0),
        "不得把全部既有子项重置为 pending 做全量重刮"
    );

    // 模拟刷新已完成；无新增文件的普通重扫不得再次排刮削。
    sqlx::query("UPDATE item SET scrape_status = 'scraped' WHERE id = ?")
        .bind(series.id)
        .execute(db.pool())
        .await
        .unwrap();
    scan(&db, &lib).await;
    assert_eq!(
        scrape_state(&db, series.id).await,
        ("scraped".to_string(), 0),
        "没有新集的重扫不应重新触发整剧刮削"
    );

    // 旧刮削仍在途（scraping）时新增真实集，也必须重新排队，避免旧结果完成后漏掉新集。
    sqlx::query("UPDATE item SET scrape_status = 'scraping' WHERE id = ?")
        .bind(series.id)
        .execute(db.pool())
        .await
        .unwrap();
    write_file(&season.join("Show S01E03.mkv"), b"e03");
    scan(&db, &lib).await;
    assert_eq!(
        scrape_state(&db, series.id).await,
        ("pending".to_string(), 0),
        "在途 scraping 剧集新增真实集应重新排入 pending"
    );
    assert_eq!(episodes(&db).await.len(), 3);
}

/// 旧库脏 tmdb_id（非正数/非数字）不得反复 Skipped→pending：进入明确 failed 终态并计数，
/// 再次消费也不会重复领取；不发起网络请求（无 key 也可验证）。
#[tokio::test]
async fn dirty_tmdb_ids_reach_failed_state_without_pending_loop() {
    let (_dir, db, _lib) = setup("meta-dirty").await;
    sqlx::query("INSERT INTO library (id, name, collection_type) VALUES (1, 'lib', 'movies')")
        .execute(db.pool())
        .await
        .unwrap();
    for (id, raw) in [(1i64, "not-a-number"), (2, "0"), (3, "-7"), (4, "12.5")] {
        sqlx::query(
            "INSERT INTO item (id, type, library_id, title, tmdb_id, scrape_status) \
             VALUES (?, 'movie', 1, ?, ?, 'pending')",
        )
        .bind(id)
        .bind(format!("Dirty {id}"))
        .bind(raw)
        .execute(db.pool())
        .await
        .unwrap();
    }
    // key 非空才会进入 Scrape 阶段；脏 ID 在请求前即被拒绝，不会访问网络。
    let stage = ScrapeStage::new(db.clone(), "test-key".to_string(), Outbound::none());
    let stats = stage.run_pending(10).await;
    assert_eq!(stats.failed, 4, "四个脏 ID 都应明确失败并计入 failed");
    for id in 1..=4 {
        assert_eq!(
            scrape_state(&db, id).await,
            ("failed".to_string(), 1),
            "脏 tmdb_id 应直接进入 failed 终态（尝试计数有界）"
        );
    }
    let again = stage.run_pending(10).await;
    assert_eq!(
        (again.failed, again.skipped),
        (0, 0),
        "failed 条目不应被反复领取"
    );
    for id in 1..=4 {
        assert_eq!(scrape_state(&db, id).await, ("failed".to_string(), 1));
    }
}

/// 旧刮削在管理员重新指定后返回：条件落库/状态迁移必须拒绝，绝不覆盖新 tmdb_id 与 pending。
#[tokio::test]
async fn stale_scrape_cannot_overwrite_new_tmdb_assignment() {
    let (_dir, db, _lib) = setup("meta-stale").await;
    sqlx::query("INSERT INTO library (id, name, collection_type) VALUES (1, 'lib', 'movies')")
        .execute(db.pool())
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO item (type, library_id, title, description, tmdb_id, scrape_status) \
         VALUES ('movie', 1, 'Local Title', '旧简介', '111', 'scraping') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let update = MovieScrapeUpdate {
        tmdb_id: "111",
        title: "旧 TMDB 片名",
        overview: "旧 TMDB 简介",
        date_air: Some("2000-01-01"),
        imdb_id: None,
        tagline: None,
        runtime_secs: Some(3600),
        status: None,
        community_rating: None,
        official_rating: None,
        production_year: Some(2000),
        sort_title: "旧 TMDB 片名",
    };
    // 管理员已改为 222 并置 pending（清掉了旧简介）。
    sqlx::query(
        "UPDATE item SET tmdb_id = '222', title = 'Local Title', description = NULL, \
         scrape_status = 'pending', scrape_attempts = 0 WHERE id = ?",
    )
    .bind(id)
    .execute(db.pool())
    .await
    .unwrap();

    // 旧领取不能再打标为 scraping。
    let marked = scrape_store::mark_scraping(&db, id, TmdbIdKind::Valid(111), Some("111"))
        .await
        .unwrap();
    assert!(
        !marked,
        "已改为新 tmdb_id 的条目不得被旧领取标记为 scraping"
    );
    assert_eq!(
        scrape_state(&db, id).await,
        ("pending".to_string(), 0),
        "新指定的 pending 状态必须保持"
    );
    // 旧刮削结果（哪怕带着以旧 ID 出发的守卫）必须被拒绝且不写入任何字段。
    let saved = scrape_store::save_movie_scrape(&db, id, "111", &update)
        .await
        .unwrap();
    assert!(!saved, "旧刮削结果不得覆盖新指定的 tmdb_id/pending");
    let (tmdb, title, desc, status): (Option<String>, String, Option<String>, String) =
        sqlx::query_as("SELECT tmdb_id, title, description, scrape_status FROM item WHERE id = ?")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(tmdb.as_deref(), Some("222"), "新指定的 tmdb_id 必须保留");
    assert_eq!(title, "Local Title", "旧刮削标题不得写入");
    assert_eq!(desc, None, "旧刮削简介不得写入");
    assert_eq!(
        status, "pending",
        "状态只在提交后生效，旧结果不得改成 scraped"
    );
    let finished = scrape_store::finish_scrape(&db, id, TmdbIdKind::Valid(111), "failed", true)
        .await
        .unwrap();
    assert!(!finished, "旧领取不得把新指定的 pending 改成 failed");
    assert_eq!(scrape_state(&db, id).await, ("pending".to_string(), 0));
}

/// 同一个 TMDB ID 的在途重新识别也不得被旧结果写回：手动识别（即使 ID 未变）会把
/// 条目重置为 pending 并清旧元数据，旧刮削的主字段落库与终态迁移都必须被守卫拒绝。
#[tokio::test]
async fn same_tmdb_reidentify_while_scraping_blocks_stale_result() {
    let (_dir, db, _lib) = setup("meta-same-id").await;
    sqlx::query("INSERT INTO library (id, name, collection_type) VALUES (1, 'lib', 'movies')")
        .execute(db.pool())
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO item (type, library_id, title, description, tmdb_id, scrape_status) \
         VALUES ('movie', 1, 'Local Title', '旧 TMDB 简介', '111', 'scraping') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    // 管理员在旧刮削进行中重新指定同一个 TMDB ID 并清旧元数据。
    assert!(
        scrape_store::manual_identify(&db, id, 111, true)
            .await
            .unwrap()
    );
    let update = MovieScrapeUpdate {
        tmdb_id: "111",
        title: "旧刮削片名",
        overview: "旧刮削简介",
        date_air: None,
        imdb_id: None,
        tagline: None,
        runtime_secs: None,
        status: None,
        community_rating: None,
        official_rating: None,
        production_year: None,
        sort_title: "旧刮削片名",
    };
    assert!(
        !scrape_store::save_movie_scrape(&db, id, "111", &update)
            .await
            .unwrap(),
        "同 ID 重新识别后已是 pending，旧在途结果不得再写成 scraped"
    );
    let (title, desc, tmdb, status, attempts, imdb): (
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT title, description, tmdb_id, scrape_status, scrape_attempts, imdb_id \
         FROM item WHERE id = ?",
    )
    .bind(id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(title, "Local Title", "旧结果不得覆盖标题");
    assert_eq!(desc, None, "手动识别清除的旧简介不得被旧结果写回");
    assert_eq!(tmdb.as_deref(), Some("111"));
    assert_eq!((status.as_str(), attempts), ("pending", 0));
    assert_eq!(imdb, None);
    assert!(
        !scrape_store::finish_scrape(&db, id, TmdbIdKind::Valid(111), "failed", true)
            .await
            .unwrap(),
        "旧领取不得把同 ID 重新识别的 pending 改写"
    );
    assert_eq!(scrape_state(&db, id).await, ("pending".to_string(), 0));
    assert!(
        scrape_store::scrape_result_token(&db, id, "111")
            .await
            .unwrap()
            .is_none(),
        "pending 状态不应颁发旧结果的写租约"
    );
}

/// 主字段写入成功后的写租约：同一个 TMDB ID 被手动识别后旧租约立即失效，
/// 后续旧关联/图片/子项写入无法通过复核；新领取则可以正常完成并取得新租约。
#[tokio::test]
async fn post_save_lease_is_invalidated_by_same_tmdb_reidentify() {
    let (_dir, db, _lib) = setup("meta-lease").await;
    sqlx::query("INSERT INTO library (id, name, collection_type) VALUES (1, 'lib', 'movies')")
        .execute(db.pool())
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO item (type, library_id, title, tmdb_id, scrape_status) \
         VALUES ('movie', 1, 'Local Title', '111', 'scraping') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let old = MovieScrapeUpdate {
        tmdb_id: "111",
        title: "旧刮削片名",
        overview: "旧刮削简介",
        date_air: Some("2000-01-01"),
        imdb_id: None,
        tagline: None,
        runtime_secs: Some(3600),
        status: None,
        community_rating: None,
        official_rating: None,
        production_year: Some(2000),
        sort_title: "旧刮削片名",
    };
    assert!(
        scrape_store::save_movie_scrape(&db, id, "111", &old)
            .await
            .unwrap()
    );
    let old_token = scrape_store::scrape_result_token(&db, id, "111")
        .await
        .unwrap()
        .expect("scraped 且 ID 一致时应取得写租约");
    assert!(
        scrape_store::scrape_token_current(&db, id, "111", &old_token)
            .await
            .unwrap()
    );

    assert!(
        scrape_store::manual_identify(&db, id, 111, true)
            .await
            .unwrap()
    );
    assert!(
        !scrape_store::scrape_token_current(&db, id, "111", &old_token)
            .await
            .unwrap(),
        "同 ID 手动识别置 pending 并刷新 updated_at 后旧写租约必须失效"
    );
    assert_eq!(scrape_state(&db, id).await, ("pending".to_string(), 0));
    let (desc,): (Option<String>,) = sqlx::query_as("SELECT description FROM item WHERE id = ?")
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(desc, None, "手动识别应清掉旧刮削简介");

    // 新的领取按同一 ID 成功落库后取得新租约；旧租约仍然无效。
    assert!(
        scrape_store::mark_scraping(&db, id, TmdbIdKind::Valid(111), Some("111"))
            .await
            .unwrap()
    );
    let new = MovieScrapeUpdate {
        title: "新刮削片名",
        overview: "新刮削简介",
        ..old
    };
    assert!(
        scrape_store::save_movie_scrape(&db, id, "111", &new)
            .await
            .unwrap()
    );
    let new_token = scrape_store::scrape_result_token(&db, id, "111")
        .await
        .unwrap()
        .expect("新结果应取得写租约");
    assert!(
        !scrape_store::scrape_token_current(&db, id, "111", &old_token)
            .await
            .unwrap(),
        "旧租约不能因新结果落库而复活"
    );
    assert!(
        scrape_store::scrape_token_current(&db, id, "111", &new_token)
            .await
            .unwrap()
    );
}

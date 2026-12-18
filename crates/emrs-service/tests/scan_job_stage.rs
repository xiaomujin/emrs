//! 扫描任务生命周期与数据库批次状态回归测试。
//!
//! 初始用例锁定 create → 条件领取（running）→ 一次结算（done）全链路；第 4 阶段
//! 用例覆盖批次 UUID 原子创建、取消不可覆盖、多挂载点单次结算、失败详情、
//! 并发领取、重启恢复与禁用收口。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use emrs_core::config::{PipelineConfig, StorageConfig};
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::stores::{library_store, scan_job_store};
use emrs_service::importer::pipeline::Pipeline;
use emrs_service::importer::stages::ScanStage;

/// 新建独立临时 SQLite 并跑完全部迁移，返回（临时根, 连接）。
async fn batch_test_db(name: &str) -> (PathBuf, Arc<Db>) {
    let dir = emrs_infra::test_support::temp_dir(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect(&StorageConfig {
        dsn: format!(
            "sqlite:{}?mode=rwc",
            dir.join("t.db").to_string_lossy().replace('\\', "/")
        ),
        max_connections: 2,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    (dir, Arc::new(db))
}

/// 构造不访问网络的流水线（仅扫描本地 STRM 夹具）。
fn batch_pipeline(db: Arc<Db>, enabled: bool) -> Arc<Pipeline> {
    Arc::new(Pipeline::new(
        db,
        PipelineConfig {
            enabled,
            poll_interval_secs: 5,
            ..Default::default()
        },
        String::new(),
        Outbound::none(),
    ))
}

/// 写入一个 STRM 媒体文件（自动创建父目录）。
fn write_strm(path: &Path, url: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, url).unwrap();
}

/// 单值 i64 查询（只用于回归断言）。
async fn count_i64(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// 轮询等待扫描任务进入指定状态（最多约 8 秒），返回最后一次观察值。
async fn wait_scan_status(db: &Db, job_id: i64, want: &str) -> Option<String> {
    let mut last = None;
    for _ in 0..160 {
        last = scan_job_store::status_of(db, job_id).await.unwrap();
        if last.as_deref() == Some(want) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    last
}

#[tokio::test]
async fn scan_job_lifecycle_transitions() {
    let (dir, db) = batch_test_db("sjl").await;
    let created = scan_job_store::create_batch(&db, &[1], "probe")
        .await
        .unwrap();
    let job = created.job_ids[0];

    // pending 可被领取
    assert_eq!(scan_job_store::pending(&db).await.len(), 1);
    let claimed = scan_job_store::claim_pending(&db, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, job);

    // running：打 started_at
    let (status, started): (String, Option<String>) =
        sqlx::query_as("SELECT status, started_at FROM scan_job WHERE id = ?")
            .bind(job)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "running");
    assert!(started.is_some(), "running 应写入 started_at");

    // done：一次写入 finished_at + 统计
    assert!(
        scan_job_store::finish(
            &db,
            job,
            "done",
            scan_job_store::ScanJobCounts {
                updated: 3,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap()
    );
    let (status, finished, updated): (String, Option<String>, i64) =
        sqlx::query_as("SELECT status, finished_at, updated_items FROM scan_job WHERE id = ?")
            .bind(job)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "done");
    assert!(finished.is_some(), "done 应写入 finished_at");
    assert_eq!(updated, 3, "media 计数应写入 updated_items");

    // 终态后不再进入消费队列
    assert!(
        scan_job_store::pending(&db).await.is_empty(),
        "done 的 job 不应再被消费"
    );
    assert!(
        scan_job_store::claim_pending(&db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 重扫去重回归：`item.title` 会被 Scrape 改写为 TMDB 标题，早期 movie/series
/// 按 title 去重导致重扫时文件名解析出的标题失配 → 同一文件重复入库
/// （movie 重复、series 连整棵 season/episode 树一起重复）。
/// 修复后以 media_source 物理路径（本地 path / strm remote_path）为复用锚。
#[tokio::test]
async fn rescan_after_title_change_does_not_duplicate_items() {
    use emrs_infra::scanner::Scanner;

    let dir = emrs_infra::test_support::temp_dir("rescan-t");
    let _ = std::fs::remove_dir_all(&dir);
    let lib = dir.join("MediaLib");
    let season_dir = lib.join("Demo Show").join("Season 1");
    std::fs::create_dir_all(&season_dir).unwrap();
    // 一部电影 strm + 一集剧集 strm（http 直链，重扫解析出稳定 remote_path）。
    std::fs::write(
        lib.join("The Demo Movie 2020.strm"),
        b"http://x/movie.mp4\n",
    )
    .unwrap();
    std::fs::write(
        season_dir.join("Demo Show S01E01.strm"),
        b"http://x/s01e01.mp4\n",
    )
    .unwrap();

    let db = Arc::new(
        Db::connect(&emrs_core::config::StorageConfig {
            dsn: format!(
                "sqlite:{}?mode=rwc",
                dir.join("r.db").to_string_lossy().replace('\\', "/")
            ),
            max_connections: 2,
        })
        .await
        .unwrap(),
    );
    db.migrate().await.unwrap();

    let scanner = Scanner::new(db.clone(), String::new());

    // 首次扫描：movie(1) + series(1) + season(1) + episode(1) = 4 条目，2 media_source。
    scanner.scan_path(&lib).await.unwrap();
    let items_after_first: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let ms_after_first: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_source")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(items_after_first, 4, "首扫应建 4 个条目");
    assert_eq!(ms_after_first, 2, "首扫应建 2 个 media_source");

    // 模拟 Scrape：把 movie / series 的 title 改写成 TMDB 标题（触发早期重复的根因条件）。
    sqlx::query("UPDATE item SET title = 'TMDB Renamed Title' WHERE type IN ('movie','series')")
        .execute(db.pool())
        .await
        .unwrap();

    // 重扫前：记录 movie 的 media_source 身份（id/uuid/created_at）。
    let ms_before: (i64, String, String) = sqlx::query_as(
        "SELECT ms.id, ms.uuid, ms.created_at FROM media_source ms \
         JOIN item i ON i.id = ms.item_id WHERE i.type = 'movie'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();

    // 再次扫描同一目录：应全部按物理路径复用既有条目，不新增。
    scanner.scan_path(&lib).await.unwrap();
    let items_after_second: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let ms_after_second: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_source")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(
        items_after_second, items_after_first,
        "重扫（title 已被改写）不得重复入库条目"
    );
    assert_eq!(
        ms_after_second, ms_after_first,
        "重扫不得重复入库 media_source"
    );

    // 重扫后：同一路径的 media_source 应原样保留（id/uuid/created_at 不变），
    // 证明走的是「重复跳过保留旧行」而非「删除再插入」（后者会换新 uuid、改 id/created_at）。
    let ms_after: (i64, String, String) = sqlx::query_as(
        "SELECT ms.id, ms.uuid, ms.created_at FROM media_source ms \
         JOIN item i ON i.id = ms.item_id WHERE i.type = 'movie'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        ms_after, ms_before,
        "重复文件重扫必须保留旧 media_source，不得换新"
    );

    // 复用命中的条目仍保有 TMDB 标题（未按目录名/文件名回退覆盖）。
    let movie_title: String = sqlx::query_scalar("SELECT title FROM item WHERE type = 'movie'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(movie_title, "TMDB Renamed Title", "复用应保留刮削后的标题");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 重扫去重回归（source_dir 锚）：给「已刮削（title 被改写）的剧」新增一集文件后重扫，
/// 不得重复建 series/season，只新增那一集 episode。早期按 title 去重 + 按 episode 路径
/// 上溯都无法覆盖「新文件路径不在库中」的情形，改以 series.source_dir（剧集目录）等值命中。
#[tokio::test]
async fn add_episode_file_to_scraped_series_no_duplicate_series() {
    use emrs_infra::scanner::Scanner;

    let dir = emrs_infra::test_support::temp_dir("rescan-add");
    let _ = std::fs::remove_dir_all(&dir);
    let lib = dir.join("MediaLib");
    let season_dir = lib.join("Demo Show").join("Season 1");
    std::fs::create_dir_all(&season_dir).unwrap();
    std::fs::write(
        season_dir.join("Demo Show S01E01.strm"),
        b"http://x/s01e01.mp4\n",
    )
    .unwrap();

    let db = Arc::new(
        Db::connect(&emrs_core::config::StorageConfig {
            dsn: format!(
                "sqlite:{}?mode=rwc",
                dir.join("a.db").to_string_lossy().replace('\\', "/")
            ),
            max_connections: 2,
        })
        .await
        .unwrap(),
    );
    db.migrate().await.unwrap();

    let scanner = Scanner::new(db.clone(), String::new());
    scanner.scan_path(&lib).await.unwrap();

    // 模拟刮削改写 series 标题（触发早期目录名失配的根因条件）。
    sqlx::query("UPDATE item SET title = 'TMDB Show Title' WHERE type = 'series'")
        .execute(db.pool())
        .await
        .unwrap();

    // 新增第二集文件到同一季目录，重扫。
    std::fs::write(
        season_dir.join("Demo Show S01E02.strm"),
        b"http://x/s01e02.mp4\n",
    )
    .unwrap();
    scanner.scan_path(&lib).await.unwrap();

    let count_type = |ty: &'static str| {
        let pool = db.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM item WHERE type = ?")
                .bind(ty)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(count_type("series").await, 1, "新增集文件不得重复建 series");
    assert_eq!(count_type("season").await, 1, "新增集文件不得重复建 season");
    assert_eq!(count_type("episode").await, 2, "两集各一条 episode");

    // source_dir 已落到 series 上（目录锚生效）。
    let src_dir: Option<String> =
        sqlx::query_scalar("SELECT source_dir FROM item WHERE type = 'series'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(
        src_dir.as_deref().unwrap_or("").ends_with("Demo Show"),
        "series.source_dir 应为剧集目录，实际 {src_dir:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 第0季（Specials）落库回归：早期 `if season_number <= 0 { season_number = 1 }`
/// 把合法的第0季与「季号未知」哨兵混为一谈，导致本地 `S00` 目录下的实体文件
/// 全被并入第一季。修复后季目录结构（season_from_dir>=0）的 0 是合法 Specials 季，
/// 必须独立建 season_number=0 的季并挂载其下，绝不落到 season_number=1。
#[tokio::test]
async fn season_zero_folder_is_not_merged_into_season_one() {
    use emrs_infra::scanner::Scanner;

    let dir = emrs_infra::test_support::temp_dir("rescan-s00");
    let _ = std::fs::remove_dir_all(&dir);
    let lib = dir.join("MediaLib");
    let s1 = lib.join("Demo Show").join("Season 1");
    let s0 = lib.join("Demo Show").join("S00");
    std::fs::create_dir_all(&s1).unwrap();
    std::fs::create_dir_all(&s0).unwrap();
    std::fs::write(s1.join("Demo Show S01E01.strm"), b"http://x/s01e01.mp4\n").unwrap();
    std::fs::write(s0.join("Demo Show S00E21.strm"), b"http://x/s00e21.mp4\n").unwrap();

    let db = Arc::new(
        Db::connect(&emrs_core::config::StorageConfig {
            dsn: format!(
                "sqlite:{}?mode=rwc",
                dir.join("s0.db").to_string_lossy().replace('\\', "/")
            ),
            max_connections: 2,
        })
        .await
        .unwrap(),
    );
    db.migrate().await.unwrap();

    let scanner = Scanner::new(db.clone(), String::new());
    scanner.scan_path(&lib).await.unwrap();

    // 两季独立：season_number=0 与 season_number=1 各一条。
    let season_nums: Vec<i64> = sqlx::query_scalar(
        "SELECT season_number FROM item WHERE type = 'season' ORDER BY season_number",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(season_nums, vec![0, 1], "S00 必须独立成第0季，不并入第一季");

    // S00E21 落在第0季之下（而非第一季）。
    let ep_season: Option<i64> = sqlx::query_scalar(
        "SELECT s.season_number FROM item e \
         JOIN item s ON s.id = e.parent_id \
         WHERE e.type = 'episode' AND e.episode_number = 21",
    )
    .fetch_optional(db.pool())
    .await
    .unwrap();
    assert_eq!(ep_season, Some(0), "S00E21 应归属第0季，实际 {ep_season:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// NFO 富元数据兜底回归：无 TMDB 时，扫描期须把 NFO 的分类/制片/标签/演员
/// （含角色、头像、profile 解析出的 TMDB 人物 id）/ 海报 / 背景 / 标量
/// （tagline/status/official_rating/community_rating）全部落库，且重扫幂等不产生重复行。
#[tokio::test]
#[allow(clippy::type_complexity)]
async fn nfo_metadata_populates_taxonomy_and_scalars() {
    use emrs_infra::scanner::Scanner;

    let dir = emrs_infra::test_support::temp_dir("nfo");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("The Movie 2020.strm"), b"http://x/movie.mp4\n").unwrap();
    let nfo = r#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>The Movie</title>
  <year>2020</year>
  <plot>一段剧情。</plot>
  <tagline>标语在此</tagline>
  <status>Finished</status>
  <certification>R-18</certification>
  <ratings>
    <rating default="true" max="10" name="themoviedb"><value>7.5</value><votes>42</votes></rating>
  </ratings>
  <uniqueid default="true" type="tmdb">478804</uniqueid>
  <uniqueid default="false" type="imdb">tt7479784</uniqueid>
  <thumb aspect="poster">http://img/poster.jpg</thumb>
  <fanart><thumb>http://img/bg1.jpg</thumb></fanart>
  <genre>惊悚</genre>
  <genre>推理</genre>
  <genre>剧情</genre>
  <studio>Atom</studio>
  <studio>Fox</studio>
  <studio>Mandarin</studio>
  <tag>revenge</tag>
  <tag>politics</tag>
  <actor>
    <name>惠英红</name>
    <role>Madame Tang</role>
    <thumb>http://img/hkr.jpg</thumb>
    <profile>https://www.themoviedb.org/person/84205</profile>
  </actor>
  <actor>
    <name>吴可熙</name>
    <role>Tang Ning</role>
    <thumb>http://img/wkx.jpg</thumb>
    <profile>https://www.themoviedb.org/person/1294367</profile>
  </actor>
  <actor>
    <name>巫书维</name>
    <role>Marco</role>
    <thumb/>
  </actor>
</movie>"#;
    std::fs::write(dir.join("The Movie 2020.nfo"), nfo).unwrap();

    let db = Arc::new(
        Db::connect(&emrs_core::config::StorageConfig {
            dsn: format!(
                "sqlite:{}?mode=rwc",
                dir.join("n.db").to_string_lossy().replace('\\', "/")
            ),
            max_connections: 2,
        })
        .await
        .unwrap(),
    );
    db.migrate().await.unwrap();

    let scanner = Scanner::new(db.clone(), String::new());
    scanner.scan_path(&dir).await.unwrap();

    let movie_id: i64 = sqlx::query_scalar("SELECT id FROM item WHERE type = 'movie'")
        .fetch_one(db.pool())
        .await
        .unwrap();

    // 分类 / 制片 / 标签：3 / 3 / 2，均关联到该电影。
    let genre_links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_genre WHERE item_id = ?")
        .bind(movie_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    let studio_links: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM item_studio WHERE item_id = ?")
            .bind(movie_id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    let tag_links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_tag WHERE item_id = ?")
        .bind(movie_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(genre_links, 3, "三个 genre 应全部落库");
    assert_eq!(studio_links, 3, "三个 studio 应全部落库");
    assert_eq!(tag_links, 2, "两个 tag 应全部落库");

    // 演员：两条带 profile 者入库（tmdb_id 取自 person/<id>），无 profile 者跳过。
    let people_links: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM item_people WHERE item_id = ?")
            .bind(movie_id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(people_links, 2, "仅两条带 profile 的演员落库");
    let (role, character): (String, Option<String>) = sqlx::query_as(
        "SELECT ip.role, ip.character_name FROM item_people ip \
         JOIN people p ON p.id = ip.people_id \
         WHERE ip.item_id = ? AND p.tmdb_id = '84205'",
    )
    .bind(movie_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(role, "Actor");
    assert_eq!(character.as_deref(), Some("Madame Tang"));
    let has_skipped: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM people WHERE tmdb_id = '2894531'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(has_skipped, 0, "无 profile 的演员不得入库");
    // 演员头像挂到 people。
    let actor_img: Option<String> = sqlx::query_scalar(
        "SELECT ii.path_url FROM item_image ii \
         JOIN item_people ip ON ip.people_id = ii.parent_id \
         JOIN people p ON p.id = ip.people_id \
         WHERE ii.parent_type = 'people' AND ii.image_type = 'primary' AND p.tmdb_id = '84205'",
    )
    .bind(movie_id)
    .fetch_optional(db.pool())
    .await
    .unwrap();
    assert_eq!(
        actor_img.as_deref(),
        Some("http://img/hkr.jpg"),
        "演员头像须落库"
    );

    // 海报 primary + 背景 backdrop。
    let primary: Option<String> = sqlx::query_scalar(
        "SELECT path_url FROM item_image WHERE parent_type='item' AND parent_id=? AND image_type='primary'",
    )
    .bind(movie_id)
    .fetch_optional(db.pool())
    .await
    .unwrap();
    assert_eq!(
        primary.as_deref(),
        Some("http://img/poster.jpg"),
        "海报不得被人像/背景覆盖"
    );
    let backdrops: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_image WHERE parent_type='item' AND parent_id=? AND image_type='backdrop'",
    )
    .bind(movie_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(backdrops, 1, "fanart 背景须落库");

    // 标量：tagline / status / official_rating / community_rating / id。
    let (tagline, status, official, community, tmdb, imdb): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT tagline, status, official_rating, community_rating, tmdb_id, imdb_id \
         FROM item WHERE id = ?",
    )
    .bind(movie_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(tagline.as_deref(), Some("标语在此"));
    assert_eq!(status.as_deref(), Some("Finished"));
    assert_eq!(official.as_deref(), Some("R-18"));
    assert_eq!(community, Some(7.5), "嵌套 ratings/value 应解析为社区评分");
    assert_eq!(tmdb.as_deref(), Some("478804"));
    assert_eq!(imdb.as_deref(), Some("tt7479784"));

    // 幂等：重扫不得产生重复的规范行/关联行。
    scanner.scan_path(&dir).await.unwrap();
    let genre_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM genre")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let studio_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM studio")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let tag_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let people_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM people")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let item_people_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_people")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let item_image_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_image")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(genre_rows, 3, "重扫 genre 表不得增长");
    assert_eq!(studio_rows, 3, "重扫 studio 表不得增长");
    assert_eq!(tag_rows, 2, "重扫 tag 表不得增长");
    assert_eq!(people_rows, 2, "重扫 people 表不得增长");
    assert_eq!(item_people_rows, 2, "重扫 item_people 不得增长");
    assert_eq!(
        item_image_rows, 4,
        "重扫 item_image 不得增长（海报1+背景1+演员2）"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 数据库扫描批次回归（第 4 阶段）
// ---------------------------------------------------------------------------

/// 批次创建必须同事务：中途失败整体回滚；成功时同批共享可跨重启的 UUID。
#[tokio::test]
async fn batch_creation_is_atomic_and_shares_batch_uuid() {
    let (dir, db) = batch_test_db("sj-batch-atomic").await;
    sqlx::query(
        "CREATE TRIGGER reject_second BEFORE INSERT ON scan_job \
         WHEN NEW.library_id = 2 BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let failed = scan_job_store::create_batch(&db, &[1, 2, 3], "admin").await;
    assert!(failed.is_err(), "中途插入失败应返回 Err");
    assert_eq!(
        count_i64(&db, "SELECT COUNT(*) FROM scan_job").await,
        0,
        "失败必须整批回滚，不能留下半批任务"
    );
    sqlx::query("DROP TRIGGER reject_second")
        .execute(db.pool())
        .await
        .unwrap();
    let created = scan_job_store::create_batch(&db, &[1, 2], "admin")
        .await
        .unwrap();
    assert_eq!(created.job_ids.len(), 2);
    assert!(
        uuid::Uuid::parse_str(&created.batch_id).is_ok(),
        "batch_id 必须是 UUID 字符串"
    );
    let rows: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT library_id, status, batch_id, triggered_by FROM scan_job ORDER BY library_id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for (idx, (lib, status, batch, by)) in rows.iter().enumerate() {
        assert_eq!(*lib, idx as i64 + 1, "按库创建的行应对应传入的库 id");
        assert_eq!(status, "pending");
        assert_eq!(
            batch.as_deref(),
            Some(created.batch_id.as_str()),
            "同批共享 batch_id"
        );
        assert_eq!(by, "admin");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 领取按 `WHERE status='pending'` 原子生效；取消不能被旧快照或收尾覆盖。
#[tokio::test]
async fn claim_is_conditional_and_cancel_is_never_overwritten() {
    let (dir, db) = batch_test_db("sj-claim").await;
    let first = scan_job_store::create_batch(&db, &[11], "admin")
        .await
        .unwrap();
    let first_job = first.job_ids[0];
    let claimed = scan_job_store::claim_pending(&db, 10).await.unwrap();
    assert_eq!(claimed.len(), 1, "一条 pending 只能被领取一次");
    assert_eq!(claimed[0].id, first_job);
    assert!(
        scan_job_store::claim_pending(&db, 10)
            .await
            .unwrap()
            .is_empty(),
        "running 任务不得重复领取"
    );
    let (status, started): (String, Option<String>) =
        sqlx::query_as("SELECT status, started_at FROM scan_job WHERE id = ?")
            .bind(first_job)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "running");
    assert!(started.is_some());

    let second = scan_job_store::create_batch(&db, &[12], "admin")
        .await
        .unwrap();
    let second_job = second.job_ids[0];
    assert!(
        scan_job_store::pending(&db)
            .await
            .iter()
            .any(|r| r.id == second_job),
        "旧快照应先看到 pending 任务"
    );
    assert!(
        scan_job_store::cancel_batch(&db, &second.batch_id)
            .await
            .unwrap(),
        "取消 pending 批次应生效"
    );
    assert!(
        !scan_job_store::claim_job(&db, second_job).await.unwrap(),
        "已取消的 pending 不得被旧快照改回 running"
    );
    assert!(
        scan_job_store::claim_pending(&db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let (status, finished): (String, Option<String>) =
        sqlx::query_as("SELECT status, finished_at FROM scan_job WHERE id = ?")
            .bind(second_job)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "canceled");
    assert!(finished.is_some(), "取消终态应写 finished_at");
    assert!(
        !scan_job_store::finish(
            &db,
            second_job,
            "done",
            scan_job_store::ScanJobCounts::default(),
            None,
        )
        .await
        .unwrap(),
        "取消后的终态不得被 done 覆盖"
    );
    assert_eq!(
        scan_job_store::status_of(&db, second_job)
            .await
            .unwrap()
            .as_deref(),
        Some("canceled")
    );

    assert!(
        scan_job_store::cancel_batch(&db, &first.batch_id)
            .await
            .unwrap(),
        "running 任务可被协作取消"
    );
    assert_eq!(
        scan_job_store::status_of(&db, first_job)
            .await
            .unwrap()
            .as_deref(),
        Some("canceled")
    );
    assert!(
        !scan_job_store::finish(
            &db,
            first_job,
            "done",
            scan_job_store::ScanJobCounts {
                updated: 9,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap(),
        "running 取消后也不得被 done 覆盖"
    );
    let updated: i64 = sqlx::query_scalar("SELECT updated_items FROM scan_job WHERE id = ?")
        .bind(first_job)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(updated, 0, "被取消的任务不应再写入计数");
    assert!(
        !scan_job_store::cancel_batch(&db, &first.batch_id)
            .await
            .unwrap(),
        "已终态批次再次取消应返回 false"
    );
    assert!(
        scan_job_store::batch_status(&db, "00000000-0000-0000-0000-000000000000")
            .await
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 同库多挂载点全部处理完后只写一次终态与计数；批次状态可按 UUID 汇总读取。
#[tokio::test]
async fn pipeline_multi_path_batch_aggregates_media_in_one_terminal_row() {
    let (dir, db) = batch_test_db("sj-multi").await;
    let root_a = dir.join("mount-a");
    let root_b = dir.join("mount-b");
    write_strm(
        &root_a.join("Alpha Movie (2026).strm"),
        "http://127.0.0.1:9100/alpha.mp4\n",
    );
    write_strm(
        &root_b.join("Beta Movie (2026).strm"),
        "http://127.0.0.1:9100/beta.mp4\n",
    );
    let lib_id = library_store::create_with_paths(
        &db,
        "双挂载库",
        "movies",
        &[root_a.display().to_string(), root_b.display().to_string()],
    )
    .await
    .unwrap();
    let pipeline = batch_pipeline(db.clone(), true);
    let created = scan_job_store::create_batch(&db, &[lib_id], "test")
        .await
        .unwrap();
    assert_eq!(
        pipeline.consume_scan_jobs().await,
        1,
        "同库两个挂载点只领取一个任务"
    );
    let job = created.job_ids[0];
    let (status, updated, added, finished, error): (
        String,
        i64,
        i64,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status, updated_items, added_items, finished_at, error FROM scan_job WHERE id = ?",
    )
    .bind(job)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(status, "done");
    assert_eq!(updated, 2, "两个挂载点的媒体数只结算一次并都计入");
    assert_eq!(added, 2, "两部电影计 2 个新增条目");
    let scanned_dirs: i64 = sqlx::query_scalar("SELECT scanned_dirs FROM scan_job WHERE id = ?")
        .bind(job)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(scanned_dirs, 2, "两个挂载点都完成处理应计 scanned_dirs=2");
    assert!(finished.is_some(), "终态应写 finished_at");
    assert!(error.is_none(), "成功任务不应有错误详情");
    assert_eq!(count_i64(&db, "SELECT COUNT(*) FROM media_source").await, 2);
    assert_eq!(
        count_i64(&db, "SELECT COUNT(*) FROM scan_job").await,
        1,
        "不得为每个挂载点各写一行"
    );
    let batch = scan_job_store::batch_status(&db, &created.batch_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.state, scan_job_store::ScanBatchState::Completed);
    assert_eq!(batch.media, 2);
    assert_eq!(batch.jobs.len(), 1);
    assert_eq!(batch.errors, 0);
    assert!(!batch.canceled);
    assert_eq!(batch.roots, vec!["双挂载库".to_string()]);
    assert!(batch.finished_at.is_some());
    assert!(batch.error.is_none());
    assert_eq!(
        pipeline.consume_scan_jobs().await,
        0,
        "已完成任务不得再次消费"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 空路径、挂载点 IO 错误与 `stats.errors > 0` 都必须落 failed 并记录错误详情。
#[tokio::test]
async fn scan_path_failures_and_stats_errors_settle_failed_with_details() {
    let (dir, db) = batch_test_db("sj-fail").await;
    let empty_lib = library_store::create_with_paths(&db, "空路径库", "movies", &[])
        .await
        .unwrap();
    let ok_root = dir.join("io-ok");
    write_strm(
        &ok_root.join("Ok Movie (2026).strm"),
        "http://127.0.0.1:9100/ok.mp4\n",
    );
    let missing_root = dir.join("io-missing");
    let io_lib = library_store::create_with_paths(
        &db,
        "IO库",
        "movies",
        &[
            ok_root.display().to_string(),
            missing_root.display().to_string(),
        ],
    )
    .await
    .unwrap();
    let bad_root = dir.join("stats-errors");
    std::fs::create_dir_all(&bad_root).unwrap();
    std::fs::write(bad_root.join("Broken Movie (2026).strm"), b"").unwrap();
    let bad_lib = library_store::create_with_paths(
        &db,
        "统计错误库",
        "movies",
        &[bad_root.display().to_string()],
    )
    .await
    .unwrap();

    let pipeline = batch_pipeline(db.clone(), true);
    let created = scan_job_store::create_batch(&db, &[empty_lib, io_lib, bad_lib], "test")
        .await
        .unwrap();
    assert_eq!(pipeline.consume_scan_jobs().await, 3);
    let rows: Vec<(i64, String, i64, Option<String>)> =
        sqlx::query_as("SELECT library_id, status, updated_items, error FROM scan_job ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, empty_lib);
    assert_eq!(rows[0].1, "failed", "空路径不得报成功");
    assert!(
        rows[0]
            .3
            .as_deref()
            .unwrap_or("")
            .contains("没有可用扫描路径"),
        "空路径应带明确错误：{:?}",
        rows[0].3
    );
    assert_eq!(rows[1].0, io_lib);
    assert_eq!(rows[1].1, "failed", "挂载点 IO 失败不得报成功");
    assert_eq!(rows[1].2, 1, "失败前已完成挂载点的计数仍应保留");
    assert!(
        rows[1].3.as_deref().unwrap_or("").contains("io-missing"),
        "IO 失败错误应包含失败挂载点：{:?}",
        rows[1].3
    );
    assert_eq!(rows[2].0, bad_lib);
    assert_eq!(rows[2].1, "failed", "stats.errors>0 不得报成功");
    assert!(
        rows[2].3.as_deref().unwrap_or("").contains("1 个错误"),
        "应记录扫描错误数：{:?}",
        rows[2].3
    );
    let io_scanned: i64 =
        sqlx::query_scalar("SELECT scanned_dirs FROM scan_job WHERE library_id = ?")
            .bind(io_lib)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(io_scanned, 1, "IO 库只完成第一个挂载点的处理");
    let batch = scan_job_store::batch_status(&db, &created.batch_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.state, scan_job_store::ScanBatchState::Failed);
    assert_eq!(batch.errors, 3, "三行失败应汇总为 errors=3");
    assert_eq!(batch.media, 1, "media 只累计非取消行的 updated_items");
    assert!(batch.error.is_some(), "失败摘要应带错误详情");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 扫描途中取消：在挂载点之间生效，不扫描剩余挂载点、不写计数、不被收尾覆盖。
#[tokio::test]
async fn cancel_during_scan_stops_before_next_mount_and_stays_cancelled() {
    let (dir, db) = batch_test_db("sj-cancel-mid").await;
    let root_a = dir.join("mount-a");
    let root_b = dir.join("mount-b");
    write_strm(
        &root_a.join("First Movie (2026).strm"),
        "http://127.0.0.1:9100/first.mp4\n",
    );
    write_strm(
        &root_b.join("Second Movie (2026).strm"),
        "http://127.0.0.1:9100/second.mp4\n",
    );
    let lib_id = library_store::create_with_paths(
        &db,
        "取消库",
        "movies",
        &[root_a.display().to_string(), root_b.display().to_string()],
    )
    .await
    .unwrap();
    let pipeline = batch_pipeline(db.clone(), true);
    let created = scan_job_store::create_batch(&db, &[lib_id], "test")
        .await
        .unwrap();
    let job = created.job_ids[0];
    sqlx::query(
        "CREATE TRIGGER cancel_on_first_media AFTER INSERT ON media_source \
         BEGIN UPDATE scan_job SET status = 'canceled', finished_at = '2026-01-01T00:00:00.000Z' \
               WHERE status = 'running'; END",
    )
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(pipeline.consume_scan_jobs().await, 1);
    let (status, updated, finished, error): (String, i64, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, updated_items, finished_at, error FROM scan_job WHERE id = ?",
        )
        .bind(job)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(status, "canceled", "取消后不得被收尾覆盖为 done/failed");
    assert_eq!(updated, 0, "被取消任务不得再写入计数");
    assert_eq!(
        finished.as_deref(),
        Some("2026-01-01T00:00:00.000Z"),
        "取消写入的终态不应被覆盖"
    );
    assert!(error.is_none(), "取消不是失败，不应写错误");
    assert_eq!(
        count_i64(&db, "SELECT COUNT(*) FROM media_source").await,
        1,
        "取消应在挂载点之间生效，不再扫描第二个挂载点"
    );
    assert_eq!(
        count_i64(&db, "SELECT COUNT(*) FROM item WHERE type = 'movie'").await,
        1
    );
    let batch = scan_job_store::batch_status(&db, &created.batch_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.state, scan_job_store::ScanBatchState::Cancelled);
    assert!(batch.canceled);
    assert_eq!(batch.errors, 0);
    assert_eq!(batch.media, 0, "取消行不计 media");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 终态写入 DB 失败不得报成功；重启先恢复 running 与 scraping 再消费队列。
#[tokio::test]
async fn finalize_database_failure_is_not_success_and_startup_recovers_before_consuming() {
    let (dir, db) = batch_test_db("sj-dbfail").await;
    let root = dir.join("db-fail-root");
    write_strm(
        &root.join("Recover Movie (2026).strm"),
        "http://127.0.0.1:9100/recover.mp4\n",
    );
    let lib_id =
        library_store::create_with_paths(&db, "恢复库", "movies", &[root.display().to_string()])
            .await
            .unwrap();
    let pipeline = batch_pipeline(db.clone(), true);
    let first = scan_job_store::create_batch(&db, &[lib_id], "test")
        .await
        .unwrap();
    assert_eq!(pipeline.consume_scan_jobs().await, 1);
    assert_eq!(
        scan_job_store::status_of(&db, first.job_ids[0])
            .await
            .unwrap()
            .as_deref(),
        Some("done")
    );
    let item_id = count_i64(&db, "SELECT id FROM item WHERE type = 'movie'").await;
    sqlx::query("UPDATE item SET scrape_status = 'scraping' WHERE id = ?")
        .bind(item_id)
        .execute(db.pool())
        .await
        .unwrap();

    sqlx::query(
        "CREATE TRIGGER reject_done BEFORE UPDATE ON scan_job WHEN NEW.status = 'done' \
         BEGIN SELECT RAISE(ABORT, 'done rejected'); END",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let second = scan_job_store::create_batch(&db, &[lib_id], "test")
        .await
        .unwrap();
    let second_job = second.job_ids[0];
    let claimed = scan_job_store::claim_pending(&db, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    let stage = ScanStage::new(db.clone());
    assert!(
        stage.run_claimed_job(&claimed[0]).await.is_err(),
        "终态写入 DB 失败必须向上报错，不能当作成功"
    );
    assert_eq!(
        scan_job_store::status_of(&db, second_job)
            .await
            .unwrap()
            .as_deref(),
        Some("running"),
        "失败后不得伪造成终态"
    );

    sqlx::query("DROP TRIGGER reject_done")
        .execute(db.pool())
        .await
        .unwrap();
    let restarted = batch_pipeline(db.clone(), true);
    restarted.start();
    assert_eq!(
        wait_scan_status(&db, second_job, "done").await.as_deref(),
        Some("done"),
        "重启应先恢复上次 running 再消费完成"
    );
    let scrape: String = sqlx::query_scalar("SELECT scrape_status FROM item WHERE id = ?")
        .bind(item_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_ne!(scrape, "scraping", "重启应恢复上次 scraping 的条目");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 流水线禁用时，启动前滞留和之后入队的扫描任务都必须落到 failed 而不是永久 pending。
#[tokio::test]
async fn disabled_pipeline_fails_pending_and_later_enqueued_scan_jobs() {
    let (dir, db) = batch_test_db("sj-disabled").await;
    let lib_id = library_store::create_with_paths(
        &db,
        "禁用库",
        "movies",
        &[dir.join("media").display().to_string()],
    )
    .await
    .unwrap();
    let first = scan_job_store::create_batch(&db, &[lib_id], "watch")
        .await
        .unwrap();
    let pipeline = batch_pipeline(db.clone(), false);
    pipeline.start();
    assert_eq!(
        wait_scan_status(&db, first.job_ids[0], "failed")
            .await
            .as_deref(),
        Some("failed"),
        "禁用时滞留的 pending 任务不应永远 pending"
    );
    let error: Option<String> = sqlx::query_scalar("SELECT error FROM scan_job WHERE id = ?")
        .bind(first.job_ids[0])
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(
        error.as_deref().unwrap_or("").contains("媒体流水线已禁用"),
        "应说明任务未执行的原因：{error:?}"
    );
    let second = scan_job_store::create_batch(&db, &[lib_id], "watch")
        .await
        .unwrap();
    pipeline.notify_scan();
    assert_eq!(
        wait_scan_status(&db, second.job_ids[0], "failed")
            .await
            .as_deref(),
        Some("failed"),
        "禁用后新入队的扫描任务也应被置为 failed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 并发消费者各自条件领取：同一 pending 行只交付一次，不重不漏。
#[tokio::test]
async fn concurrent_claims_hand_out_each_pending_row_once() {
    let (dir, db) = batch_test_db("sj-claim-concurrent").await;
    let libs: Vec<i64> = (1..=8).collect();
    let created = scan_job_store::create_batch(&db, &libs, "test")
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        scan_job_store::claim_pending(&db, 10),
        scan_job_store::claim_pending(&db, 10)
    );
    let mut ids: Vec<i64> = a
        .unwrap()
        .into_iter()
        .chain(b.unwrap())
        .map(|job| job.id)
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, created.job_ids, "并发领取应不重不漏");
    assert_eq!(
        count_i64(
            &db,
            "SELECT COUNT(*) FROM scan_job WHERE status = 'running'"
        )
        .await,
        8
    );
    assert!(
        scan_job_store::claim_pending(&db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

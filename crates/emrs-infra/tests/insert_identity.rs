//! 插入身份回归：SQLite AFTER INSERT 触发器在目标表再插一行更大 id 的干扰行
//! （`WHEN` 限定防递归），确认各写路径返回「本次 INSERT」的 id 而不是全表最大 id；
//! 同时覆盖建库失败整体回滚，以及分类、演员和真实扫描不被干扰行带偏。

use std::path::Path;
use std::sync::Arc;

use emrs_core::config::StorageConfig;
use emrs_infra::db::Db;
use emrs_infra::scanner::Scanner;
use emrs_infra::stores::{library_store, scan_job_store, taxonomy_store};

/// 固定时间戳，避免测试依赖系统时钟。
const NOW: &str = "2026-01-01T00:00:00.000Z";

/// 单连接内存 SQLite：触发器与事务在同一连接上生效，每个用例互不共享。
async fn setup() -> Db {
    let db = Db::connect(&StorageConfig {
        dsn: "sqlite::memory:".to_string(),
        max_connections: 1,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    db
}

/// 执行无需绑定参数、可能含触发器等 DDL 的测试 SQL。
async fn exec(db: &Db, sql: &str) {
    sqlx::query(sql).execute(db.pool()).await.unwrap();
}

/// 执行无绑定参数的单个 `i64` 查询。
async fn value(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// 写入文件并自动创建父目录。
fn write(path: &Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// 扫描任务：AFTER INSERT 触发器再插一条更大 id 的干扰行，`create` 仍须返回本次 id。
#[tokio::test]
async fn scan_job_create_returns_inserted_id_not_trigger_row() {
    let db = setup().await;
    exec(
        &db,
        "CREATE TRIGGER inject_scan_job AFTER INSERT ON scan_job \
         WHEN NEW.triggered_by <> 'decoy' \
         BEGIN INSERT INTO scan_job (library_id, status, triggered_by) \
               VALUES (NEW.library_id + 100, 'pending', 'decoy'); END",
    )
    .await;
    let id = scan_job_store::create(&db, 7, "manual").await.unwrap();
    let row: (i64, String) =
        sqlx::query_as("SELECT library_id, triggered_by FROM scan_job WHERE id = ?")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        row,
        (7, "manual".to_string()),
        "create 必须返回本次插入行，而不是 AFTER INSERT 触发器插入的干扰行"
    );
    assert_eq!(
        value(&db, "SELECT COUNT(*) FROM scan_job").await,
        2,
        "触发器应已插入一条干扰行"
    );
}

/// 按路径 get-or-create：library 的 AFTER INSERT 干扰行不得被当成新库 id。
#[tokio::test]
async fn get_or_create_by_path_returns_inserted_library_id_not_trigger_row() {
    let db = setup().await;
    exec(
        &db,
        "CREATE TRIGGER inject_library AFTER INSERT ON library \
         WHEN NEW.name <> 'decoy library' \
         BEGIN INSERT INTO library (name, collection_type) \
               VALUES ('decoy library', 'movies'); END",
    )
    .await;
    let id = library_store::get_or_create_by_path(&db, "Real Library", "/media/real")
        .await
        .unwrap();
    let (name, bound_id): (String, i64) = sqlx::query_as(
        "SELECT l.name, lp.library_id FROM library_path lp \
         JOIN library l ON l.id = lp.library_id WHERE lp.path = ?",
    )
    .bind("/media/real")
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        name, "Real Library",
        "library_path 应绑定到本次创建的真实库"
    );
    assert_eq!(bound_id, id, "返回的 id 应与 library_path 绑定的库一致");
    assert_eq!(value(&db, "SELECT COUNT(*) FROM library").await, 2);
    let again = library_store::get_or_create_by_path(&db, "Ignored Name", "/media/real")
        .await
        .unwrap();
    assert_eq!(again, id, "已有路径应复用同一库 id");
}

/// 建库与绑定路径必须原子：路径插入失败时，刚插入的 library 行整体回滚。
#[tokio::test]
async fn get_or_create_by_path_rolls_back_library_when_path_insert_fails() {
    let db = setup().await;
    exec(
        &db,
        "CREATE TRIGGER fail_path BEFORE INSERT ON library_path \
         WHEN NEW.path = '/media/broken' \
         BEGIN SELECT RAISE(ABORT, 'path boom'); END",
    )
    .await;
    let err = library_store::get_or_create_by_path(&db, "Rollback Library", "/media/broken")
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("path boom"),
        "应保留底层 sqlite 原因: {err:#}"
    );
    assert_eq!(
        value(&db, "SELECT COUNT(*) FROM library").await,
        0,
        "路径绑定失败必须回滚刚插入的 library"
    );
    assert_eq!(value(&db, "SELECT COUNT(*) FROM library_path").await, 0);
}

/// genre/studio/tag：按 tmdb_id 与按 name 的 upsert 都返回本次真实 id；
/// 插入失败（触发器 ABORT）时返回 0，不能拿表里已存在的无关行顶替。
#[tokio::test]
async fn taxonomy_upserts_return_inserted_ids_and_zero_on_failed_insert() {
    for table in ["genre", "studio", "tag"] {
        let db = setup().await;
        exec(
            &db,
            &format!(
                "CREATE TRIGGER inject_{table} AFTER INSERT ON {table} \
                 WHEN NEW.name NOT LIKE 'decoy%' \
                 BEGIN INSERT INTO {table} (name) VALUES ('decoy {table}'); END"
            ),
        )
        .await;
        let id = taxonomy_store::upsert_named(&db, table, "tmdb-real", "Real Named", NOW).await;
        let (name, tmdb): (String, Option<String>) =
            sqlx::query_as(&format!("SELECT name, tmdb_id FROM {table} WHERE id = ?"))
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(
            (name.as_str(), tmdb.as_deref()),
            ("Real Named", Some("tmdb-real")),
            "{table}: upsert_named 必须返回本次真实插入行"
        );
        assert_eq!(
            value(&db, &format!("SELECT COUNT(*) FROM {table}")).await,
            2,
            "{table}: 触发器应已插入干扰行"
        );

        let by_name = taxonomy_store::upsert_by_name(&db, table, "Real By Name").await;
        let got: String = sqlx::query_scalar(&format!("SELECT name FROM {table} WHERE id = ?"))
            .bind(by_name)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(
            got, "Real By Name",
            "{table}: upsert_by_name 必须返回本次真实插入行"
        );

        // 失败分支：表里先有无关行；旧实现插入失败后会按最大 id 误取它。
        let db = setup().await;
        exec(
            &db,
            &format!("INSERT INTO {table} (name) VALUES ('unrelated')"),
        )
        .await;
        exec(
            &db,
            &format!(
                "CREATE TRIGGER fail_{table} BEFORE INSERT ON {table} \
                 WHEN NEW.name = 'fail name' \
                 BEGIN SELECT RAISE(ABORT, 'taxonomy boom'); END"
            ),
        )
        .await;
        assert_eq!(
            taxonomy_store::upsert_by_name(&db, table, "fail name").await,
            0,
            "{table}: 插入失败时 upsert_by_name 不得返回无关行 id"
        );
        assert_eq!(
            taxonomy_store::upsert_named(&db, table, "tmdb-fail", "fail name", NOW).await,
            0,
            "{table}: 插入失败时 upsert_named 不得返回无关行 id"
        );
        assert_eq!(
            value(&db, &format!("SELECT COUNT(*) FROM {table}")).await,
            1,
            "{table}: 失败后表内仍只有原来的无关行"
        );
    }
}

/// 真实扫描：library 已提前建立；对 item/people/genre/studio/tag 都装 AFTER INSERT
/// 干扰触发器，扫描出的电影、剧集树、分类关联与演员必须全部指向真实行。
#[tokio::test]
async fn scan_links_real_items_taxonomy_and_people_behind_trigger_rows() {
    let root = tempfile::tempdir().unwrap();
    let lib_dir = root.path().join("library");
    write(&lib_dir.join("Identity Movie (2024).mkv"), b"movie");
    write(
        &lib_dir.join("Identity Movie (2024).nfo"),
        br#"<movie>
  <title>Identity Movie</title>
  <genre>Drama</genre>
  <studio>Real Studio</studio>
  <tag>real-tag</tag>
  <actor>
    <name>Real Actor</name>
    <role>Lead</role>
    <thumb>https://img.example/actor.jpg</thumb>
    <profile>https://www.themoviedb.org/person/84205</profile>
  </actor>
</movie>"#,
    );
    write(
        &lib_dir.join("Identity Show/Season 1/Identity Show S01E01.mkv"),
        b"episode",
    );

    let db = Arc::new(setup().await);
    let canonical = std::fs::canonicalize(&lib_dir).unwrap();
    let lib_path = emrs_infra::scanner::normalize_canonical_path(&canonical);
    let library_id = library_store::get_or_create_by_path(&db, "library", &lib_path)
        .await
        .unwrap();

    for sql in [
        "CREATE TRIGGER inject_item AFTER INSERT ON item WHEN NEW.title <> 'decoy item' \
         BEGIN INSERT INTO item (type, parent_id, library_id, title) \
               VALUES ('movie', NULL, NEW.library_id, 'decoy item'); END",
        "CREATE TRIGGER inject_people AFTER INSERT ON people WHEN NEW.name <> 'decoy person' \
         BEGIN INSERT INTO people (tmdb_id, name) \
               VALUES ('decoy-' || NEW.id, 'decoy person'); END",
        "CREATE TRIGGER inject_genre AFTER INSERT ON genre WHEN NEW.name NOT LIKE 'decoy%' \
         BEGIN INSERT INTO genre (name) VALUES ('decoy genre'); END",
        "CREATE TRIGGER inject_studio AFTER INSERT ON studio WHEN NEW.name NOT LIKE 'decoy%' \
         BEGIN INSERT INTO studio (name) VALUES ('decoy studio'); END",
        "CREATE TRIGGER inject_tag AFTER INSERT ON tag WHEN NEW.name NOT LIKE 'decoy%' \
         BEGIN INSERT INTO tag (name) VALUES ('decoy tag'); END",
    ] {
        exec(&db, sql).await;
    }

    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(&lib_dir)
        .await
        .unwrap();
    assert_eq!(stats.errors, 0, "扫描不应有错误");
    assert_eq!(
        (stats.movies, stats.series, stats.episodes),
        (1, 1, 1),
        "应识别一部电影与一部单集"
    );

    // 电影：媒体源应挂在本次真实插入的 movie item 上，而不是触发器塞入的 decoy item。
    let movie: (i64, i64) = sqlx::query_as(
        "SELECT id, library_id FROM item WHERE type = 'movie' AND title = 'Identity Movie'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(movie.1, library_id, "真实电影应属于真实库");
    let movie_sources: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_source WHERE item_id = ?")
            .bind(movie.0)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        movie_sources, 1,
        "电影媒体源应挂在返回的真实 movie id 上，而非 decoy item"
    );

    // 分类/制片/标签：关联必须指向本次真实插入的规范行（名称来自 NFO，而非 decoy）。
    let genres: Vec<String> = sqlx::query_scalar(
        "SELECT g.name FROM item_genre ig JOIN genre g ON g.id = ig.genre_id \
         WHERE ig.item_id = ? ORDER BY g.name",
    )
    .bind(movie.0)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        genres,
        vec!["Drama".to_string()],
        "分类关联不得指向 decoy genre"
    );
    let studios: Vec<String> = sqlx::query_scalar(
        "SELECT s.name FROM item_studio isx JOIN studio s ON s.id = isx.studio_id \
         WHERE isx.item_id = ? ORDER BY s.name",
    )
    .bind(movie.0)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        studios,
        vec!["Real Studio".to_string()],
        "制片关联不得指向 decoy studio"
    );
    let tags: Vec<String> = sqlx::query_scalar(
        "SELECT t.name FROM item_tag it JOIN tag t ON t.id = it.tag_id \
         WHERE it.item_id = ? ORDER BY t.name",
    )
    .bind(movie.0)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        tags,
        vec!["real-tag".to_string()],
        "标签关联不得指向 decoy tag"
    );

    // 演员：people 的真实行（tmdb_id/name）与头像必须由本次插入 id 关联。
    let people: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.tmdb_id, p.name FROM item_people ip JOIN people p ON p.id = ip.people_id \
         WHERE ip.item_id = ?",
    )
    .bind(movie.0)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        people,
        vec![("84205".to_string(), "Real Actor".to_string())],
        "演员关联必须指向真实 people 行，而非 decoy person"
    );
    let actor_image: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_image ii JOIN people p ON p.id = ii.parent_id \
         WHERE ii.parent_type = 'people' AND p.tmdb_id = '84205' \
           AND ii.path_url = 'https://img.example/actor.jpg'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(actor_image, 1, "演员头像应挂在真实 people id 上");
    assert_eq!(
        value(
            &db,
            "SELECT COUNT(*) FROM people WHERE name = 'decoy person'"
        )
        .await,
        1,
        "people 触发器应确实插入了一条干扰行"
    );

    // 剧集树：真实 series → season → episode，单集媒体源挂在真实 episode 上。
    let series: Option<i64> =
        sqlx::query_scalar("SELECT id FROM item WHERE type = 'series' AND title = 'Identity Show'")
            .fetch_optional(db.pool())
            .await
            .unwrap();
    let series = series.expect("应存在真实 series 行");
    let season: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM item WHERE type = 'season' AND parent_id = ? AND season_number = 1",
    )
    .bind(series)
    .fetch_optional(db.pool())
    .await
    .unwrap();
    let season = season.expect("真实 series 下应有真实 season 子项，而不是挂在 decoy item 上");
    let episode: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM item WHERE type = 'episode' AND parent_id = ? AND episode_number = 1",
    )
    .bind(season)
    .fetch_optional(db.pool())
    .await
    .unwrap();
    let episode = episode.expect("真实 season 下应有真实 episode 子项，而不是挂在 decoy item 上");
    let episode_sources: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_source WHERE item_id = ? AND protocol = 'file'",
    )
    .bind(episode)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        episode_sources, 1,
        "单集媒体源应挂在真实 season→episode 树上"
    );
}

/// 新建电影与首个媒体源原子写入：SQLite 触发器让首源 INSERT 失败时，整部新电影
/// 一并回滚且不留下无来源条目；已有电影、来源及其 uuid 不受影响。
#[tokio::test]
async fn scan_new_movie_rolls_back_when_first_source_insert_fails() {
    let root = tempfile::tempdir().unwrap();
    let lib_dir = root.path().join("library");
    write(&lib_dir.join("Stable Movie (2023).mkv"), b"existing");
    let db = Arc::new(setup().await);
    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(&lib_dir)
        .await
        .unwrap();
    assert_eq!(stats.errors, 0, "先建立一部已有来源的正常电影");
    let (stable_id, stable_source_id, stable_uuid): (i64, i64, String) = sqlx::query_as(
        "SELECT i.id, ms.id, ms.uuid FROM item i JOIN media_source ms ON ms.item_id = i.id \
         WHERE i.type = 'movie' AND i.title = 'Stable Movie'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();

    write(&lib_dir.join("Broken Import (2024).mkv"), b"broken");
    exec(
        &db,
        "CREATE TRIGGER fail_first_source BEFORE INSERT ON media_source \
         WHEN NEW.name = 'Broken Import (2024).mkv' \
         BEGIN SELECT RAISE(ABORT, 'source boom'); END",
    )
    .await;

    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(&lib_dir)
        .await
        .unwrap();
    assert_eq!(stats.errors, 1, "首源插入失败应计为单文件错误");
    assert_eq!(
        value(
            &db,
            "SELECT COUNT(*) FROM item WHERE type = 'movie' AND title = 'Broken Import'"
        )
        .await,
        0,
        "媒体源插入失败必须回滚同一事务内插入的新电影"
    );
    assert_eq!(
        value(
            &db,
            "SELECT COUNT(*) FROM media_source WHERE name = 'Broken Import (2024).mkv'"
        )
        .await,
        0,
        "触发器应阻止失败来源落库"
    );
    assert_eq!(
        value(
            &db,
            "SELECT COUNT(*) FROM item i WHERE i.type = 'movie' \
             AND NOT EXISTS (SELECT 1 FROM media_source ms WHERE ms.item_id = i.id)"
        )
        .await,
        0,
        "扫描失败后不得留下无来源电影"
    );
    let stable_after: (i64, i64, String) = sqlx::query_as(
        "SELECT i.id, ms.id, ms.uuid FROM item i JOIN media_source ms ON ms.item_id = i.id \
         WHERE i.type = 'movie' AND i.title = 'Stable Movie'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(
        stable_after,
        (stable_id, stable_source_id, stable_uuid),
        "失败回滚不得借用删除已有条目或来源作为补偿"
    );
}

/// 真实扫描遇到 people 插入失败（BEFORE INSERT ABORT）：
/// 表里已有无关人物时也不得把演员关联到它，且不得新增人物行。
#[tokio::test]
async fn scan_actor_insert_failure_does_not_link_unrelated_person() {
    let root = tempfile::tempdir().unwrap();
    let lib_dir = root.path().join("library");
    write(&lib_dir.join("Failure Movie (2024).mkv"), b"movie");
    write(
        &lib_dir.join("Failure Movie (2024).nfo"),
        br#"<movie>
  <title>Failure Movie</title>
  <actor>
    <name>Real Actor</name>
    <profile>https://www.themoviedb.org/person/84205</profile>
  </actor>
</movie>"#,
    );
    let db = Arc::new(setup().await);
    // 旧实现会在插入失败后按全表最大 id 误取这行无关人物。
    exec(
        &db,
        "INSERT INTO people (tmdb_id, name) VALUES ('999', 'Unrelated Person')",
    )
    .await;
    exec(
        &db,
        "CREATE TRIGGER fail_people BEFORE INSERT ON people \
         WHEN NEW.name = 'Real Actor' \
         BEGIN SELECT RAISE(ABORT, 'people boom'); END",
    )
    .await;

    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(&lib_dir)
        .await
        .unwrap();
    assert_eq!(
        stats.errors, 0,
        "people 写入失败由扫描降级，不应导致整文件扫描失败"
    );
    let movie_id: i64 =
        sqlx::query_scalar("SELECT id FROM item WHERE type = 'movie' AND title = 'Failure Movie'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let links: Vec<String> = sqlx::query_scalar(
        "SELECT p.name FROM item_people ip JOIN people p ON p.id = ip.people_id \
         WHERE ip.item_id = ?",
    )
    .bind(movie_id)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(
        links.is_empty(),
        "people 插入失败后不得把演员关联到已存在的无关人物: {links:?}"
    );
    assert_eq!(
        value(&db, "SELECT COUNT(*) FROM people").await,
        1,
        "people 插入失败不得新增人物行"
    );
}

/// admin 建库后端：`create_with_paths` 在单事务内插入库与全部挂载点，
/// 返回本次真实库 id；第二条路径失败时库和第一条路径一起回滚。
#[tokio::test]
async fn create_with_paths_returns_real_id_and_rolls_back_on_failure() {
    let db = setup().await;
    exec(
        &db,
        "CREATE TRIGGER inject_library AFTER INSERT ON library \
         WHEN NEW.name <> 'decoy library' \
         BEGIN INSERT INTO library (name, collection_type) \
               VALUES ('decoy library', 'movies'); END",
    )
    .await;
    let paths = vec!["/media/a".to_string(), "/media/b".to_string()];
    let id = library_store::create_with_paths(&db, "Created Library", "movies", &paths)
        .await
        .unwrap();
    let real: (String, String) =
        sqlx::query_as("SELECT name, collection_type FROM library WHERE id = ?")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        (real.0.as_str(), real.1.as_str()),
        ("Created Library", "movies"),
        "create_with_paths 必须返回本次插入的库 id"
    );
    let bound: Vec<(String, i64)> =
        sqlx::query_as("SELECT path, library_id FROM library_path ORDER BY sort_order, id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        bound,
        vec![("/media/a".to_string(), id), ("/media/b".to_string(), id)],
        "两条挂载点都应在同一事务内绑定到真实库"
    );
    assert_eq!(
        library_store::find_id_by_path(&db, "/media/b")
            .await
            .unwrap(),
        Some(id)
    );
    assert_eq!(
        value(
            &db,
            "SELECT COUNT(*) FROM library WHERE name = 'decoy library'"
        )
        .await,
        1,
        "触发器应确实插入一条干扰库"
    );

    // 第二条路径插入失败：库行与第一条路径都必须回滚。
    let db = setup().await;
    exec(
        &db,
        "CREATE TRIGGER fail_second_path BEFORE INSERT ON library_path \
         WHEN NEW.path = '/media/fail' \
         BEGIN SELECT RAISE(ABORT, 'path boom'); END",
    )
    .await;
    let err = library_store::create_with_paths(
        &db,
        "Rollback Created",
        "movies",
        &["/media/ok".to_string(), "/media/fail".to_string()],
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("path boom"));
    assert_eq!(
        value(&db, "SELECT COUNT(*) FROM library").await,
        0,
        "建库事务失败不得留下库行"
    );
    assert_eq!(
        value(&db, "SELECT COUNT(*) FROM library_path").await,
        0,
        "建库事务失败不得留下部分挂载点"
    );
}

/// admin 更新后端：`update_with_paths` 原子替换名称/类型/挂载点；路径写入失败时
/// 名称、类型与原挂载点全部回滚；库不存在返回 false。
#[tokio::test]
async fn update_with_paths_replaces_paths_and_rolls_back_on_failure() {
    let db = setup().await;
    let id =
        library_store::create_with_paths(&db, "Old Name", "movies", &["/media/old".to_string()])
            .await
            .unwrap();
    assert!(
        library_store::update_with_paths(
            &db,
            id,
            "New Name",
            Some("tvshows"),
            &["/media/new-a".to_string(), "/media/new-b".to_string()],
        )
        .await
        .unwrap()
    );
    let (name, ct): (String, String) =
        sqlx::query_as("SELECT name, collection_type FROM library WHERE id = ?")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!((name.as_str(), ct.as_str()), ("New Name", "tvshows"));
    let bound: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM library_path WHERE library_id = ? ORDER BY sort_order, id",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(bound, vec!["/media/new-a", "/media/new-b"]);
    assert!(
        !library_store::update_with_paths(&db, 999_999, "X", None, &["/media/x".to_string()])
            .await
            .unwrap(),
        "不存在的库应返回 false"
    );

    exec(
        &db,
        "CREATE TRIGGER fail_update_path BEFORE INSERT ON library_path \
         WHEN NEW.path = '/media/fail' \
         BEGIN SELECT RAISE(ABORT, 'update path boom'); END",
    )
    .await;
    let err = library_store::update_with_paths(
        &db,
        id,
        "Should Roll Back",
        None,
        &["/media/kept".to_string(), "/media/fail".to_string()],
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("update path boom"));
    let (name2, ct2): (String, String) =
        sqlx::query_as("SELECT name, collection_type FROM library WHERE id = ?")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        (name2.as_str(), ct2.as_str()),
        ("New Name", "tvshows"),
        "路径失败必须回滚库名称与类型"
    );
    let bound2: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM library_path WHERE library_id = ? ORDER BY sort_order, id",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        bound2,
        vec!["/media/new-a", "/media/new-b"],
        "路径失败必须恢复原挂载点，不得清空后只留部分"
    );
}

//! 第 7 阶段方言写路径的 SQLite 行为回归：用户状态（收藏/开播/进度/已看）与
//! 分类关联写入。SQLite 场景使用独立的单连接内存库并跑完全部迁移，不连接外网或实库。
//! PG/MySQL 的运行时验收只在显式设置隔离测试库环境变量并加 `--ignored` 时执行；
//! 默认运行仅保留 SQL 选择的单元断言，不把它们计作实库通过。

use emrs_core::config::StorageConfig;
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::db::Db;
use emrs_infra::stores::item_store::{
    self, child_counts_batch, get_item, get_season, link_genre, link_person, link_studio, link_tag,
};
use emrs_infra::stores::user_data_store::{
    get_user_data, mark_played, mark_started, toggle_favorite, upsert_progress,
};

/// 新建独立单连接内存 SQLite 并执行全部迁移。
async fn setup() -> Db {
    let cfg = StorageConfig {
        dsn: "sqlite::memory:".into(),
        max_connections: 1,
    };
    let db = Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    db
}

/// 执行测试夹具 SQL（固定字面量，不需要绑定）。
async fn exec(db: &Db, sql: &str) {
    sqlx::query(sql).execute(db.pool()).await.unwrap();
}

/// 单参数整数 `COUNT(*)` 查询。
async fn count(db: &Db, sql: &str, id: i64) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn toggle_favorite_new_and_existing_rows_keep_activity_time() {
    let db = setup().await;

    // 首次收藏：新行由 INSERT 的默认值生成 created_at/updated_at，UPDATE 不碰时间。
    toggle_favorite(&db, 7, 101, true).await.unwrap();
    let row: (i64, Option<String>, String, String) = sqlx::query_as(
        "SELECT is_favorite, last_played_date, created_at, updated_at \
         FROM user_item_data WHERE user_id = 7 AND item_id = 101",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(row.0, 1);
    assert!(row.1.is_none(), "收藏不应补写 last_played_date");
    assert_eq!(row.2, row.3, "首次收藏不应把 updated_at 改到插入时间之后");

    // 历史行：固定 updated_at、last_played_date 为 NULL，收藏/取消收藏都不得改写。
    exec(
        &db,
        "UPDATE user_item_data SET updated_at = '2024-01-01T00:00:00.0000000Z', \
         is_favorite = 0 WHERE user_id = 7 AND item_id = 101",
    )
    .await;
    toggle_favorite(&db, 7, 101, true).await.unwrap();
    toggle_favorite(&db, 7, 101, false).await.unwrap();
    let row: (i64, Option<String>, String) = sqlx::query_as(
        "SELECT is_favorite, last_played_date, updated_at \
         FROM user_item_data WHERE user_id = 7 AND item_id = 101",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(row.0, 0);
    assert!(row.1.is_none());
    assert_eq!(row.2, "2024-01-01T00:00:00.0000000Z");
}

#[tokio::test]
async fn mark_started_counts_and_preserves_favorite() {
    let db = setup().await;

    // 新用户首播：插入一行默认值后计数 0 → 1。
    mark_started(&db, 7, 201).await.unwrap();
    let ud = get_user_data(&db, 7, 201).await.unwrap().unwrap();
    assert_eq!((ud.play_count, ud.played, ud.is_favorite), (1, 0, 0));
    assert!(ud.last_played_date.is_some());

    // 已收藏的条目再次开播：计数递增，收藏状态保留。
    toggle_favorite(&db, 7, 201, true).await.unwrap();
    mark_started(&db, 7, 201).await.unwrap();
    let ud = get_user_data(&db, 7, 201).await.unwrap().unwrap();
    assert_eq!((ud.play_count, ud.is_favorite), (2, 1));
}

#[tokio::test]
async fn upsert_progress_updates_position_and_played() {
    let db = setup().await;

    toggle_favorite(&db, 7, 301, true).await.unwrap();
    mark_started(&db, 7, 301).await.unwrap();
    upsert_progress(&db, 7, 301, 12_345, false).await.unwrap();

    let ud = get_user_data(&db, 7, 301).await.unwrap().unwrap();
    assert_eq!(ud.playback_position_ticks, Some(123_450_000));
    assert_eq!((ud.played, ud.play_count, ud.is_favorite), (0, 1, 1));
    assert!(ud.last_played_date.is_some());

    // 明确进度 0 与看完：played 更新为 1，开播计数/收藏不受影响。
    upsert_progress(&db, 7, 301, 0, true).await.unwrap();
    let ud = get_user_data(&db, 7, 301).await.unwrap().unwrap();
    assert_eq!(ud.playback_position_ticks, Some(0));
    assert_eq!((ud.played, ud.play_count, ud.is_favorite), (1, 1, 1));
}

#[tokio::test]
async fn mark_played_sets_and_clears_read_state() {
    let db = setup().await;

    mark_started(&db, 7, 401).await.unwrap();
    mark_played(&db, 7, 401, true).await.unwrap();
    let ud = get_user_data(&db, 7, 401).await.unwrap().unwrap();
    assert_eq!((ud.played, ud.play_count), (1, 1));
    let seen = ud.last_played_date.clone();
    assert!(seen.is_some(), "标记已看应记录 last_played_date");

    // 标记未看只改 played 与 updated_at，不抹掉最后播放时间、不改播放次数。
    mark_played(&db, 7, 401, false).await.unwrap();
    let ud = get_user_data(&db, 7, 401).await.unwrap().unwrap();
    assert_eq!((ud.played, ud.play_count), (0, 1));
    assert_eq!(ud.last_played_date, seen);
}

#[tokio::test]
async fn get_user_data_keeps_nullable_fields_and_bool_ints() {
    let db = setup().await;

    assert!(get_user_data(&db, 9, 501).await.unwrap().is_none());

    toggle_favorite(&db, 9, 501, true).await.unwrap();
    let ud = get_user_data(&db, 9, 501).await.unwrap().unwrap();
    assert_eq!((ud.played, ud.is_favorite, ud.play_count), (0, 1, 0));
    assert_eq!(ud.playback_position_ticks, None);
    assert_eq!(ud.last_played_date, None);

    exec(
        &db,
        "INSERT INTO user_item_data \
         (user_id, item_id, played, play_count, playback_position_ticks, last_played_date, is_favorite) \
         VALUES (9, 502, 1, 4, 777, '2024-02-03T04:05:06.0000000Z', 1)",
    )
    .await;
    let ud = get_user_data(&db, 9, 502).await.unwrap().unwrap();
    assert_eq!((ud.played, ud.is_favorite, ud.play_count), (1, 1, 4));
    assert_eq!(ud.playback_position_ticks, Some(777));
    assert_eq!(
        ud.last_played_date.as_deref(),
        Some("2024-02-03T04:05:06.0000000Z")
    );
}

#[tokio::test]
async fn link_relations_skip_duplicates_and_keep_original_sort_order() {
    let db = setup().await;

    link_genre(&db, 1, 10).await.unwrap();
    link_genre(&db, 1, 10).await.unwrap();

    link_studio(&db, 1, 20, 3).await.unwrap();
    link_studio(&db, 1, 20, 9).await.unwrap();

    link_tag(&db, 1, 30, 2).await.unwrap();
    link_tag(&db, 1, 30, 8).await.unwrap();

    link_person(&db, 1, 40, "Actor", Some("甲"), 1)
        .await
        .unwrap();
    link_person(&db, 1, 40, "Actor", Some("乙"), 5)
        .await
        .unwrap();
    link_person(&db, 1, 40, "Director", None, 7).await.unwrap();

    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM item_genre WHERE item_id = ?", 1).await,
        1
    );
    let studio_sort: i64 = sqlx::query_scalar(
        "SELECT sort_order FROM item_studio WHERE item_id = 1 AND studio_id = 20",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(studio_sort, 3, "重复 studio 关联不得覆盖旧 sort_order");
    let tag_sort: i64 =
        sqlx::query_scalar("SELECT sort_order FROM item_tag WHERE item_id = 1 AND tag_id = 30")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(tag_sort, 2, "重复 tag 关联不得覆盖旧 sort_order");

    let people: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT role, character_name, sort_order FROM item_people \
         WHERE item_id = 1 AND people_id = 40 ORDER BY role",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        people,
        vec![
            ("Actor".to_string(), Some("甲".to_string()), 1),
            ("Director".to_string(), None, 7),
        ],
        "同角色重复关联保留首次角色名/排序，不同角色单独成行"
    );
}

#[tokio::test]
async fn link_write_errors_propagate_instead_of_being_swallowed() {
    let db = setup().await;

    // 用触发器制造非唯一约束失败：ON CONFLICT 目标不会吞掉 RAISE(ABORT)，必须返回 Err。
    exec(
        &db,
        "CREATE TRIGGER abort_genre BEFORE INSERT ON item_genre \
         WHEN NEW.genre_id = 99 BEGIN SELECT RAISE(ABORT, 'genre fail'); END",
    )
    .await;
    exec(
        &db,
        "CREATE TRIGGER abort_studio BEFORE INSERT ON item_studio \
         WHEN NEW.studio_id = 99 BEGIN SELECT RAISE(ABORT, 'studio fail'); END",
    )
    .await;
    exec(
        &db,
        "CREATE TRIGGER abort_tag BEFORE INSERT ON item_tag \
         WHEN NEW.tag_id = 99 BEGIN SELECT RAISE(ABORT, 'tag fail'); END",
    )
    .await;
    exec(
        &db,
        "CREATE TRIGGER abort_people BEFORE INSERT ON item_people \
         WHEN NEW.people_id = 99 BEGIN SELECT RAISE(ABORT, 'people fail'); END",
    )
    .await;

    assert!(link_genre(&db, 1, 99).await.is_err());
    assert!(link_studio(&db, 1, 99, 0).await.is_err());
    assert!(link_tag(&db, 1, 99, 0).await.is_err());
    assert!(link_person(&db, 1, 99, "Actor", None, 0).await.is_err());

    // 重复主键仍按旧语义成功跳过（不触发上面的拒写条件）。
    link_genre(&db, 1, 10).await.unwrap();
    link_genre(&db, 1, 10).await.unwrap();
}

#[tokio::test]
async fn conflict_target_only_ignores_duplicate_keys_not_check_failures() {
    let db = setup().await;

    // 同名表换成带 CHECK 的版本：唯一键重复仍跳过，CHECK 违反必须返回 Err。
    exec(&db, "DROP TABLE item_genre").await;
    exec(
        &db,
        "CREATE TABLE item_genre ( \
         item_id INTEGER NOT NULL, genre_id INTEGER NOT NULL CHECK (genre_id >= 0), \
         PRIMARY KEY (item_id, genre_id))",
    )
    .await;
    link_genre(&db, 1, 7).await.unwrap();
    link_genre(&db, 1, 7).await.unwrap();
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM item_genre WHERE item_id = ?", 1).await,
        1
    );
    assert!(
        link_genre(&db, 1, -1).await.is_err(),
        "CHECK 违反不得被 ON CONFLICT 忽略"
    );

    exec(&db, "DROP TABLE item_studio").await;
    exec(
        &db,
        "CREATE TABLE item_studio ( \
         item_id INTEGER NOT NULL, studio_id INTEGER NOT NULL CHECK (studio_id >= 0), \
         sort_order INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (item_id, studio_id))",
    )
    .await;
    link_studio(&db, 1, 8, 4).await.unwrap();
    link_studio(&db, 1, 8, 9).await.unwrap();
    assert!(link_studio(&db, 1, -1, 0).await.is_err());

    exec(&db, "DROP TABLE item_tag").await;
    exec(
        &db,
        "CREATE TABLE item_tag ( \
         item_id INTEGER NOT NULL, tag_id INTEGER NOT NULL CHECK (tag_id >= 0), \
         sort_order INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (item_id, tag_id))",
    )
    .await;
    link_tag(&db, 1, 9, 2).await.unwrap();
    link_tag(&db, 1, 9, 5).await.unwrap();
    assert!(link_tag(&db, 1, -1, 0).await.is_err());

    exec(&db, "DROP TABLE item_people").await;
    exec(
        &db,
        "CREATE TABLE item_people ( \
         item_id INTEGER NOT NULL, people_id INTEGER NOT NULL CHECK (people_id >= 0), \
         role TEXT NOT NULL DEFAULT 'Actor', character_name TEXT, \
         sort_order INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (item_id, people_id, role))",
    )
    .await;
    link_person(&db, 1, 10, "Actor", Some("甲"), 1)
        .await
        .unwrap();
    link_person(&db, 1, 10, "Actor", Some("乙"), 6)
        .await
        .unwrap();
    assert!(link_person(&db, 1, -1, "Actor", None, 0).await.is_err());

    exec(&db, "DROP TABLE user_item_data").await;
    exec(
        &db,
        "CREATE TABLE user_item_data ( \
         id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER NOT NULL, \
         item_id INTEGER NOT NULL CHECK (item_id > 0), \
         played INTEGER NOT NULL DEFAULT 0, play_count INTEGER NOT NULL DEFAULT 0, \
         playback_position_ticks INTEGER, last_played_date TEXT, \
         is_favorite INTEGER NOT NULL DEFAULT 0, \
         created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')), \
         updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')), \
         UNIQUE (user_id, item_id))",
    )
    .await;
    toggle_favorite(&db, 1, 5, true).await.unwrap();
    toggle_favorite(&db, 1, 5, false).await.unwrap();
    assert!(
        toggle_favorite(&db, 1, 0, true).await.is_err(),
        "用户数据插入的 CHECK 违反不得被 ON CONFLICT 忽略"
    );
}

#[tokio::test]
async fn user_data_write_errors_propagate() {
    let db = setup().await;

    exec(
        &db,
        "CREATE TRIGGER abort_user_item_data BEFORE UPDATE ON user_item_data \
         WHEN NEW.item_id = 77 BEGIN SELECT RAISE(ABORT, 'user data fail'); END",
    )
    .await;
    assert!(toggle_favorite(&db, 1, 77, true).await.is_err());
    assert!(upsert_progress(&db, 1, 77, 10, false).await.is_err());
    assert!(mark_played(&db, 1, 77, true).await.is_err());
    assert!(mark_started(&db, 1, 77).await.is_err());
}

#[tokio::test]
async fn item_reads_and_filters_handle_user_booleans() {
    let db = setup().await;

    // 电影 1/2/4 有用户数据，3 没有；剧集树 10 → 季 11 → 集 12(已看)/13(无数据)。
    exec(
        &db,
        "INSERT INTO item (id, type, library_id, title) VALUES \
         (1, 'movie', 1, 'A'), (2, 'movie', 1, 'B'), (3, 'movie', 1, 'C'), (4, 'movie', 1, 'D'), \
         (10, 'series', 1, 'S'), \
         (11, 'season', 1, 'S1'), (12, 'episode', 1, 'E1'), (13, 'episode', 1, 'E2')",
    )
    .await;
    exec(
        &db,
        "UPDATE item SET parent_id = 10, season_number = 1 WHERE id = 11",
    )
    .await;
    exec(
        &db,
        "UPDATE item SET parent_id = 11, season_number = 1, episode_number = 1 WHERE id = 12",
    )
    .await;
    exec(
        &db,
        "UPDATE item SET parent_id = 11, season_number = 1, episode_number = 2 WHERE id = 13",
    )
    .await;
    exec(
        &db,
        "INSERT INTO user_item_data \
         (user_id, item_id, played, play_count, playback_position_ticks, is_favorite) VALUES \
         (5, 1, 1, 2, 50000000, 1), \
         (5, 2, 1, 1, NULL, 0), \
         (5, 4, 0, 1, 300000000, 1), \
         (5, 11, 1, 1, NULL, 1), \
         (5, 12, 1, 1, NULL, 0)",
    )
    .await;

    // get_item / get_season 的 CASE 投影：PG 布尔与 SQLite 0/1 都能读成 ItemRow 整数。
    let item1 = get_item(&db, 1, 5).await.unwrap().unwrap();
    assert_eq!(
        (
            item1.is_complete,
            item1.is_favorite,
            item1.play_count,
            item1.play_ms
        ),
        (1, 1, 2, 5000)
    );
    let item3 = get_item(&db, 3, 5).await.unwrap().unwrap();
    assert_eq!(
        (
            item3.is_complete,
            item3.is_favorite,
            item3.play_count,
            item3.play_ms
        ),
        (0, 0, 0, 0),
        "缺失用户数据时布尔保持 0"
    );

    let season = get_season(&db, 11, 5).await.unwrap().unwrap();
    assert_eq!(
        (season.is_complete, season.is_favorite, season.play_count),
        (1, 1, 1)
    );

    // 统一查询：收藏、已看（TRUE/FALSE）过滤保持 NULL 语义（无用户数据的 3 属未看）。
    let movies = |extra: ItemQuery| ItemQuery {
        user_id: 5,
        item_types: vec![ItemType::Movie],
        ..extra
    };
    let all = item_store::query_items(&db, &movies(ItemQuery::default()))
        .await
        .unwrap();
    assert_eq!(all.total, 4);

    let fav = item_store::query_items(
        &db,
        &movies(ItemQuery {
            is_favorite: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(fav.total, 2);
    let mut fav_ids: Vec<i64> = fav.items.iter().map(|i| i.id).collect();
    fav_ids.sort_unstable();
    assert_eq!(fav_ids, vec![1, 4]);

    let played = item_store::query_items(
        &db,
        &movies(ItemQuery {
            is_played: Some(true),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let mut played_ids: Vec<i64> = played.items.iter().map(|i| i.id).collect();
    played_ids.sort_unstable();
    assert_eq!(played_ids, vec![1, 2]);

    let unplayed = item_store::query_items(
        &db,
        &movies(ItemQuery {
            is_played: Some(false),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let mut unplayed_ids: Vec<i64> = unplayed.items.iter().map(|i| i.id).collect();
    unplayed_ids.sort_unstable();
    assert_eq!(unplayed_ids, vec![3, 4]);

    let fav_unplayed = item_store::query_items(
        &db,
        &movies(ItemQuery {
            is_favorite: true,
            is_played: Some(false),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(fav_unplayed.total, 1);
    assert_eq!(fav_unplayed.items[0].id, 4);

    // 活跃会话与未看计数：同样只把 played = 0 视为未看完。
    let active = item_store::list_active_sessions(&db, 5).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, 4);
    assert_eq!(
        (
            active[0].is_complete,
            active[0].is_favorite,
            active[0].play_ms
        ),
        (0, 1, 30000)
    );

    let counts = child_counts_batch(&db, std::slice::from_ref(&season), 5)
        .await
        .unwrap();
    let (total, unplayed, _) = counts.get(&11).copied().unwrap();
    assert_eq!((total, unplayed), (2, 1));
}

/// 连接显式指定的隔离测试库并执行迁移，用于 MySQL/PostgreSQL 的可选验收。
async fn connect_explicit_test_db(env_name: &str) -> Db {
    let dsn = std::env::var(env_name).unwrap_or_else(|_| {
        panic!("需要设置 {env_name} 指向专用空测试库后使用 --ignored 显式运行")
    });
    assert!(!dsn.trim().is_empty(), "{env_name} 不得为空");
    let db = Db::connect(&StorageConfig {
        dsn,
        max_connections: 2,
    })
    .await
    .expect("连接隔离测试库失败");
    db.migrate().await.expect("隔离测试库迁移失败");
    db
}

/// 通过公开 store 接口验证非 SQLite 的收藏/开播/进度/已看及分类关联写入；
/// 使用固定高编号避免与迁移冒烟测试的少量数据相撞，重复运行以增量断言为准。
async fn exercise_user_state_and_relations(db: &Db) {
    let user_id = 8_810_001;
    let item_id = 8_810_002;

    toggle_favorite(db, user_id, item_id, true).await.unwrap();
    let before = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(before.is_favorite, 1);
    assert_eq!(before.played, 0);

    mark_started(db, user_id, item_id).await.unwrap();
    let started = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(started.play_count, before.play_count + 1);
    assert_eq!(started.is_favorite, 1);
    assert!(started.last_played_date.is_some());

    upsert_progress(db, user_id, item_id, 12_345, false)
        .await
        .unwrap();
    let progress = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(progress.playback_position_ticks, Some(123_450_000));
    assert_eq!((progress.played, progress.is_favorite), (0, 1));

    mark_played(db, user_id, item_id, true).await.unwrap();
    let watched = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(
        (watched.played, watched.play_count),
        (1, started.play_count)
    );
    mark_played(db, user_id, item_id, false).await.unwrap();
    let unwatched = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(unwatched.played, 0);
    assert_eq!(unwatched.play_count, started.play_count);

    toggle_favorite(db, user_id, item_id, false).await.unwrap();
    let cleared = get_user_data(db, user_id, item_id).await.unwrap().unwrap();
    assert_eq!(cleared.is_favorite, 0);

    link_genre(db, item_id, 9_881_001).await.unwrap();
    link_genre(db, item_id, 9_881_001).await.unwrap();
    link_studio(db, item_id, 9_881_002, 1).await.unwrap();
    link_studio(db, item_id, 9_881_002, 4).await.unwrap();
    link_tag(db, item_id, 9_881_003, 2).await.unwrap();
    link_tag(db, item_id, 9_881_003, 5).await.unwrap();
    link_person(db, item_id, 9_881_004, "Actor", Some("Test"), 0)
        .await
        .unwrap();
    link_person(db, item_id, 9_881_004, "Actor", Some("Other"), 9)
        .await
        .unwrap();
}

/// 可选 MySQL 实库验收；未提供隔离测试库时通过 `--ignored <name>` 明确失败。
#[tokio::test]
#[ignore = "需要设置 EMRS_TEST_MYSQL_URL 指向专用空测试库，并使用 --ignored 显式运行"]
async fn mysql_user_state_and_relations_roundtrip() {
    let db = connect_explicit_test_db("EMRS_TEST_MYSQL_URL").await;
    exercise_user_state_and_relations(&db).await;
}

/// 可选 PostgreSQL 实库验收；未提供隔离测试库时通过 `--ignored <name>` 明确失败。
#[tokio::test]
#[ignore = "需要设置 EMRS_TEST_PG_URL 指向专用空测试库，并使用 --ignored 显式运行"]
async fn postgres_user_state_and_relations_roundtrip() {
    let db = connect_explicit_test_db("EMRS_TEST_PG_URL").await;
    exercise_user_state_and_relations(&db).await;
}

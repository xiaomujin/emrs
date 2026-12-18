//! 集成测试：后台媒体树单层懒加载端点 `/admin/tree/children`。
//!
//! 直接种入 库 → 剧 → 季 → 集(+media_source) → 电影，逐层验证返回的形状、可展开标志、
//! 集首源路径，以及缺参 400。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use emrs_core::config::Config;
use emrs_infra::cache::MemoryCache;
use emrs_infra::db::Db;
use emrs_server::{AppState, router};

async fn test_state() -> AppState {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("media-tree-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );

    let cfg = Config {
        emby: emrs_core::config::EmbyConfig {
            server_id: "test-server".into(),
            server_name: "emrs-media-tree".into(),
            api_key: "master-key-1".into(),
        },
        storage: emrs_core::config::StorageConfig {
            dsn,
            max_connections: 4,
        },
        ..Config::default()
    };
    let db = Db::connect(&cfg.storage).await.unwrap();
    db.migrate().await.unwrap();

    let admin_hash = emrs_core::auth::hash_password("admin123").unwrap();
    sqlx::query("INSERT INTO \"user\" (username, password_hash, role) VALUES (?, ?, 'admin')")
        .bind("admin")
        .bind(&admin_hash)
        .execute(db.pool())
        .await
        .unwrap();

    let db = Arc::new(db);
    AppState {
        db: db.clone(),
        cache: Arc::new(MemoryCache::new()),
        cfg: Arc::new(cfg),
        drivers: Arc::new(emrs_infra::cloud::build_registry()),
        http: Arc::new(emrs_infra::http_client::HttpClient::none()),
        jobs: Arc::new(emrs_service::job::JobManager::new()),
        watcher: Arc::new(emrs_infra::watcher::LibraryWatcher::new(db.clone())),
        block_cache: Arc::new(emrs_infra::block_cache::BlockCache::new(
            emrs_infra::block_cache::BlockCacheConfig::default(),
        )),
        pipeline: Arc::new(emrs_service::importer::pipeline::Pipeline::new(
            db.clone(),
            emrs_core::config::PipelineConfig {
                enabled: false,
                ..Default::default()
            },
            String::new(),
            emrs_infra::http_client::Outbound::none(),
        )),
        cache_facade: Arc::new(emrs_infra::cache::CacheFacade::new(Arc::new(
            emrs_infra::cache::TwoTierCache::new(Arc::new(MemoryCache::new()), None),
        ))),
    }
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn admin_login(state: &AppState) -> String {
    let app = router(state.clone());
    let res = app
        .oneshot(
            Request::post("/admin/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "username": "admin", "password": "admin123" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    json_body(res).await["token"].as_str().unwrap().to_string()
}

/// 种一棵完整层级：库 TreeTV → 剧 Demo Show → 季1 → 集1（带首源），另加一部电影。
/// 返回 (library_id, series_id, season_id, episode_id, movie_id)。
async fn seed_hierarchy(state: &AppState) -> (i64, i64, i64, i64, i64) {
    let pool = state.db.pool();
    sqlx::query("INSERT INTO library (name, collection_type) VALUES (?, 'tvshows')")
        .bind("TreeTV")
        .execute(pool)
        .await
        .unwrap();
    let lib: i64 = sqlx::query_scalar("SELECT id FROM library WHERE name = ?")
        .bind("TreeTV")
        .fetch_one(pool)
        .await
        .unwrap();

    let ins_item = |title: &str, ty: &str, parent: Option<i64>| {
        let pool2 = pool.clone();
        let title = title.to_string();
        let ty = ty.to_string();
        async move {
            sqlx::query(
                "INSERT INTO item (type, parent_id, library_id, title, season_number, episode_number) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(&ty)
            .bind(parent)
            .bind(lib)
            .bind(&title)
            .bind(if ty == "season" { Some(1i64) } else { None })
            .bind(if ty == "episode" { Some(1i64) } else { None })
            .execute(&pool2)
            .await
            .unwrap();
            sqlx::query_scalar::<_, i64>("SELECT id FROM item WHERE title = ? AND type = ?")
                .bind(&title)
                .bind(&ty)
                .fetch_one(&pool2)
                .await
                .unwrap()
        }
    };

    let series = ins_item("Demo Show", "series", None).await;
    let season = ins_item("Season 1", "season", Some(series)).await;
    let episode = ins_item("Ep 1", "episode", Some(season)).await;
    let movie = ins_item("Demo Movie", "movie", None).await;

    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, protocol, path) \
         VALUES (?, ?, ?, 'file', ?)",
    )
    .bind("ms-tree-1")
    .bind(episode)
    .bind("Ep 1.mkv")
    .bind("/media/tree/ep01.mkv")
    .execute(pool)
    .await
    .unwrap();

    (lib, series, season, episode, movie)
}

async fn get_children(state: &AppState, token: &str, query: &str) -> Value {
    let app = router(state.clone());
    let res = app
        .oneshot(
            Request::get(format!("/admin/tree/children{query}"))
                .header("X-Emby-Token", token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "query={query}");
    json_body(res).await
}

fn find(items: &[Value], id: i64) -> &Value {
    items
        .iter()
        .find(|v| v["id"].as_i64() == Some(id))
        .unwrap_or_else(|| panic!("id {id} not found"))
}

#[tokio::test]
async fn tree_children_levels() {
    let state = test_state().await;
    let (lib, series, season, episode, movie) = seed_hierarchy(&state).await;
    let token = admin_login(&state).await;

    // 1. 库顶层：movie + series，series 可展开、movie 叶子。
    let r = get_children(&state, &token, &format!("?library_id={lib}")).await;
    let items = r["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "library children = movie+series");
    assert_eq!(find(items, series)["type"], "series");
    assert_eq!(find(items, series)["has_children"], json!(true));
    // 顶层只含 movie/series，季/集不应出现。
    assert!(!items.iter().any(|v| v["id"].as_i64() == Some(episode)));
    assert!(!items.iter().any(|v| v["id"].as_i64() == Some(season)));

    // 2. 展开 series → 季（可展开）。
    let r = get_children(&state, &token, &format!("?parent_id={series}")).await;
    let items = r["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let s = find(items, season);
    assert_eq!(s["type"], "season");
    assert_eq!(s["has_children"], json!(true));
    assert_eq!(s["season_number"], json!(1));

    // 3. 展开 season → 集（叶子，带首源路径 + protocol 归一 file→local）。
    let r = get_children(&state, &token, &format!("?parent_id={season}")).await;
    let items = r["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let e = find(items, episode);
    assert_eq!(e["type"], "episode");
    assert_eq!(e["has_children"], json!(false));
    assert_eq!(e["is_virtual"], json!(false));
    assert_eq!(e["media"]["name"], "Ep 1.mkv");
    assert_eq!(e["media"]["path_type"], "local");
    assert_eq!(e["media"]["path_url"], "/media/tree/ep01.mkv");

    // 4. 展开 movie → 空（无 item 子级）。
    let r = get_children(&state, &token, &format!("?parent_id={movie}")).await;
    assert_eq!(r["items"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn tree_children_requires_param() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let app = router(state.clone());
    let res = app
        .oneshot(
            Request::get("/admin/tree/children")
                .header("X-Emby-Token", token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

/// 种入一部已刮削、带旧标识/文本元数据/分类关联/图片的电影；返回其 id。
async fn seed_identified_movie(state: &AppState, library_id: i64, title: &str) -> i64 {
    let pool = state.db.pool();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO item (type, library_id, title, tmdb_id, imdb_id, tvdb_id, \
         scrape_status, scrape_attempts, description, tagline, end_date, runtime, \
         community_rating, official_rating) \
         VALUES ('movie', ?, ?, '999', 'tt-old', 'tv-old', 'scraped', 3, \
                 '旧简介', '旧标语', '2020-01-01', 5400, 5.5, 'PG') RETURNING id",
    )
    .bind(library_id)
    .bind(title)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO genre (name) VALUES ('旧分类')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO item_genre (item_id, genre_id) \
         SELECT ?, id FROM genre WHERE name = '旧分类' LIMIT 1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO item_image (parent_type, parent_id, image_type, path_url) \
         VALUES ('item', ?, 'primary', 'http://img/old.jpg')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// 通过真实管理端路由 POST 手动识别请求，返回状态码与 JSON 响应体。
async fn post_identify(state: &AppState, token: &str, id: i64, body: Value) -> (StatusCode, Value) {
    let app = router(state.clone());
    let res = app
        .oneshot(
            Request::post(format!("/admin/library/items/{id}/identify"))
                .header("X-Emby-Token", token)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// 读取手动识别相关的条目字段与关联/图片计数。
async fn identify_snapshot(
    state: &AppState,
    id: i64,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
    Option<String>,
    i64,
    i64,
) {
    let pool = state.db.pool();
    let row: (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        i64,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT tmdb_id, imdb_id, tvdb_id, scrape_status, scrape_attempts, description \
             FROM item WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let genres: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_genre WHERE item_id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    let images: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_image WHERE parent_id = ? AND parent_type = 'item'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.0, row.1, row.2, row.3, row.4, row.5, genres, images)
}

/// 管理端手动识别：仅接受正数 TMDB ID；非法输入 400 且不得清理旧元数据或改状态。
#[tokio::test]
async fn identify_rejects_invalid_tmdb_ids_without_touching_item() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let (lib, _, _, _, _) = seed_hierarchy(&state).await;
    let id = seed_identified_movie(&state, lib, "Identify Invalid").await;
    let before = identify_snapshot(&state, id).await;
    assert_eq!(before.0.as_deref(), Some("999"));
    assert_eq!(before.3, "scraped");

    for raw in [
        "",
        "abc",
        "0",
        "-5",
        "12abc",
        "1.5",
        " 550 ",
        "9223372036854775808",
    ] {
        let (status, _) = post_identify(&state, &token, id, json!({ "tmdb_id": raw })).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "非法 tmdb_id {raw:?} 应返回 400"
        );
        assert_eq!(
            identify_snapshot(&state, id).await,
            before,
            "非法 tmdb_id {raw:?} 不得改动条目、关联或图片"
        );
    }
}

/// 合法手动识别：同一事务里更新为正数 ID/pending 并清旧元数据；clear_metadata=false 保留关联。
#[tokio::test]
async fn identify_updates_and_clears_old_metadata() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let (lib, _, _, _, _) = seed_hierarchy(&state).await;
    let id = seed_identified_movie(&state, lib, "Identify Valid").await;
    let (status, body) = post_identify(&state, &token, id, json!({ "tmdb_id": "550" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], json!(id));
    assert_eq!(body["tmdb_id"], json!("550"));
    assert_eq!(body["scrape_status"], json!("pending"));
    let snap = identify_snapshot(&state, id).await;
    assert_eq!(snap.0.as_deref(), Some("550"), "tmdb_id 应更新为指定值");
    assert_eq!(
        (snap.1.as_deref(), snap.2.as_deref()),
        (None, None),
        "旧 imdb/tvdb 应清空"
    );
    assert_eq!(
        (snap.3.as_str(), snap.4),
        ("pending", 0),
        "应重置为 pending 且尝试归零"
    );
    assert_eq!(snap.5, None, "旧简介应清空");
    assert_eq!((snap.6, snap.7), (0, 0), "旧分类关联与图片应清空");
    #[derive(sqlx::FromRow)]
    struct ClearedFields {
        runtime: Option<i64>,
        community_rating: Option<f64>,
        tagline: Option<String>,
        official_rating: Option<String>,
        end_date: Option<String>,
    }
    let cleared: ClearedFields = sqlx::query_as(
        "SELECT runtime, community_rating, tagline, official_rating, end_date FROM item WHERE id = ?",
    )
    .bind(id)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(cleared.runtime, None);
    assert_eq!(cleared.community_rating, None);
    assert_eq!(cleared.tagline, None);
    assert_eq!(cleared.official_rating, None);
    assert_eq!(cleared.end_date, None);

    let keep_id = seed_identified_movie(&state, lib, "Identify Keep").await;
    let (status, _) = post_identify(
        &state,
        &token,
        keep_id,
        json!({ "tmdb_id": "551", "clear_metadata": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let snap = identify_snapshot(&state, keep_id).await;
    assert_eq!(snap.0.as_deref(), Some("551"));
    assert_eq!((snap.3.as_str(), snap.4), ("pending", 0));
    assert_eq!(
        snap.5.as_deref(),
        Some("旧简介"),
        "clear_metadata=false 应保留文本元数据"
    );
    assert_eq!(
        (snap.6, snap.7),
        (1, 1),
        "clear_metadata=false 应保留关联与图片"
    );
}

/// 手动识别的事务原子性：清旧中途失败必须全部回滚，状态只在提交后生效。
#[tokio::test]
async fn identify_rolls_back_all_changes_when_clearing_fails() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let (lib, _, _, _, _) = seed_hierarchy(&state).await;
    let id = seed_identified_movie(&state, lib, "Identify Rollback").await;
    let before = identify_snapshot(&state, id).await;
    sqlx::query(
        "CREATE TRIGGER fail_identify_image BEFORE DELETE ON item_image \
         BEGIN SELECT RAISE(ABORT, 'image boom'); END",
    )
    .execute(state.db.pool())
    .await
    .unwrap();
    let (status, _) = post_identify(&state, &token, id, json!({ "tmdb_id": "550" })).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "清旧失败应返回 500"
    );
    assert_eq!(
        identify_snapshot(&state, id).await,
        before,
        "事务失败必须回滚 tmdb_id/pending/文本清理以及先前已执行的分类删除"
    );
}

/// 手动识别仅接受 movie/series；不存在的条目、季或集返回 404 且不改数据。
#[tokio::test]
async fn identify_rejects_missing_or_child_items() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let (_lib, _series, _season, episode, _movie) = seed_hierarchy(&state).await;
    for id in [episode, 999_999] {
        let (status, _) = post_identify(&state, &token, id, json!({ "tmdb_id": "550" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "id {id} 不应可手动识别");
    }
    let snap = identify_snapshot(&state, episode).await;
    assert_eq!(snap.0, None);
    assert_eq!(snap.3, "pending");
}

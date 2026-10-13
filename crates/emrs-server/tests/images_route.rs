//! 图片路由契约测试：`GET /Items/{id}/Images/{*image_path}`。
//!
//! 锁定当前设计：**唯一入口是 `?tag=img-{id}`**（egress 在 `ImageTags` /
//! `BackdropImageTags` 里发 `img-{图片行 id}`，见 `emby::dto::shared`）。
//! 路径段 `{id}` 与 `{*image_path}` 只为匹配 Emby 客户端的 URL 形状而注册，
//! **不参与任何查询**：`item_image` 只按 tag 里的图片行 id 精确命中。
//!
//! 若将来要恢复「按 `{id}` 前缀分流 + 按 image_path 归一化类型查库」，
//! 先改本文件的断言——这四条就是当前对外的契约。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

use emrs_core::config::Config;
use emrs_infra::cache::MemoryCache;
use emrs_infra::db::Db;
use emrs_server::{AppState, router};

/// 独立 sqlite 临时库的 AppState（与 http.rs 同构，仅保留本文件所需字段）。
async fn test_state() -> AppState {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("img-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );

    let cfg = Config {
        emby: emrs_core::config::EmbyConfig {
            server_id: "test-server".into(),
            server_name: "emrs-test".into(),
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
            emrs_infra::cache::TwoTierCache::new(
                Arc::new(emrs_infra::cache::MemoryCache::new()),
                None,
            ),
        ))),
    }
}

/// 写入一行 item primary 图片，返回图片行 id。
async fn seed_primary_image(db: &Db, url: &str) -> i64 {
    sqlx::query(
        "INSERT INTO item_image (parent_type, parent_id, image_type, path_type, path_url) \
         VALUES ('item', 1, 'primary', 'url', ?)",
    )
    .bind(url)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query_scalar("SELECT id FROM item_image ORDER BY id DESC LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

/// 契约 1：`?tag=img-{图片行 id}` 命中 → 默认（`http.image_proxy=false`）重定向到原始 URL。
#[tokio::test]
async fn tag_hit_redirects_to_stored_url() {
    let state = test_state().await;
    let img_id = seed_primary_image(&state.db, "https://cdn.example.com/a.jpg").await;
    let app = router(state);

    let res = app
        .oneshot(get(&format!("/Items/i-1/Images/Primary?tag=img-{img_id}")))
        .await
        .unwrap();

    assert_eq!(
        res.status(),
        StatusCode::PERMANENT_REDIRECT,
        "默认 image_proxy=false 应重定向"
    );
    assert_eq!(
        res.headers().get(header::LOCATION).unwrap(),
        "https://cdn.example.com/a.jpg"
    );
}

/// 契约 2：只给路径、不给 `tag` → 404。路径段不查库。
#[tokio::test]
async fn path_without_tag_is_not_found() {
    let state = test_state().await;
    let _img_id = seed_primary_image(&state.db, "https://cdn.example.com/a.jpg").await;
    let app = router(state);

    let res = app.oneshot(get("/Items/i-1/Images/Primary")).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "路径段不参与查询，无 tag 即 404"
    );
}

/// 契约 3：路径里的 `{id}` 被忽略——即使它指向不存在的对象，tag 命中照样返回。
#[tokio::test]
async fn path_id_is_ignored() {
    let state = test_state().await;
    let img_id = seed_primary_image(&state.db, "https://cdn.example.com/b.jpg").await;
    let app = router(state);

    let res = app
        .oneshot(get(&format!(
            "/Items/p-999999/Images/Backdrop/0.jpg?tag=img-{img_id}"
        )))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        res.headers().get(header::LOCATION).unwrap(),
        "https://cdn.example.com/b.jpg"
    );
}

/// 契约 4：只有 `img-{行 id}` 前缀的 tag 能命中；裸数字、其他前缀、不存在的行一律 404。
#[tokio::test]
async fn only_image_row_tag_hits() {
    let state = test_state().await;
    let _img_id = seed_primary_image(&state.db, "https://cdn.example.com/a.jpg").await;
    let app = router(state);

    for tag in ["i-1", "42", "img-999999"] {
        let res = app
            .clone()
            .oneshot(get(&format!("/Items/i-1/Images/Primary?tag={tag}")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "tag={tag} 不应命中");
    }
}

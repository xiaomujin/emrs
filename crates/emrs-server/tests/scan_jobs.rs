//! 集成测试：扫描 job 化轮询 + 目录监听闭环。
//!
//! 验收标准："扫描任务异步化、watch 增量入库"。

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

const API_KEY: &str = "master-key-1";

async fn test_state() -> AppState {
    test_state_with(true, "").await
}

/// 按流水线开关与 TMDB key 构造隔离测试状态；禁用的流水线不启动消费者。
async fn test_state_with(pipeline_enabled: bool, tmdb_api_key: &str) -> AppState {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("scan-jobs-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );

    let cfg = Config {
        emby: emrs_core::config::EmbyConfig {
            server_id: "test-server".into(),
            server_name: "emrs-scan-jobs".into(),
            api_key: API_KEY.into(),
        },
        storage: emrs_core::config::StorageConfig {
            dsn,
            max_connections: 4,
        },
        playback: emrs_core::config::PlaybackConfig {
            signing_key: Some("test-signing-key".into()),
            ..Default::default()
        },
        tmdb: emrs_core::config::TmdbConfig {
            api_key: tmdb_api_key.into(),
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

    // 元数据分离后 scan/start 只入队 scan_job，扫描消费依赖流水线——测试内启动
    let pipeline = Arc::new(emrs_service::importer::pipeline::Pipeline::new(
        db.clone(),
        emrs_core::config::PipelineConfig {
            enabled: pipeline_enabled,
            ..Default::default()
        },
        tmdb_api_key.to_string(),
        emrs_infra::http_client::Outbound::none(),
    ));
    if pipeline_enabled {
        pipeline.start();
    }

    AppState {
        db: db.clone(),
        cache: Arc::new(MemoryCache::new()),
        cfg: Arc::new(cfg.clone()),
        drivers: Arc::new(emrs_infra::cloud::build_registry()),
        http: Arc::new(emrs_infra::http_client::HttpClient::none()),
        jobs: Arc::new(emrs_service::job::JobManager::new()),
        watcher: Arc::new(emrs_infra::watcher::LibraryWatcher::new(db.clone())),
        block_cache: Arc::new(emrs_infra::block_cache::BlockCache::new(
            emrs_infra::block_cache::BlockCacheConfig::default(),
        )),
        pipeline,
        cache_facade: Arc::new(emrs_infra::cache::CacheFacade::new(Arc::new(
            emrs_infra::cache::TwoTierCache::new(
                Arc::new(emrs_infra::cache::MemoryCache::new()),
                None,
            ),
        ))),
    }
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn auth(req: Request<Body>, token: &str) -> Request<Body> {
    let mut r = req;
    r.headers_mut()
        .insert("X-Emby-Token", token.parse().unwrap());
    r
}

/// admin 登录拿 token。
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

/// 建 STRM 样例库（含一部电影），返回库根路径。
fn make_library(strm_content: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = emrs_infra::test_support::temp_dir(&format!("scan-jobs-lib-{n}"));
    let movies = root.join("Movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::write(movies.join("Scan Movie (2026).strm"), strm_content).unwrap();
    root
}

// ---------------------------------------------------------------------------
// 1. 扫描 job 化：start → 轮询 completed → summary 有统计
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scan_job_lifecycle() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let lib = make_library("http://127.0.0.1:9100/scan-movie.mp4");

    let app = router(state.clone());

    // 建库（入库 library 表）
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/libraries")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "name": "扫描任务测试库", "paths": [lib.display().to_string()] })
                        .to_string(),
                ))
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 启动异步扫描
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/library/scan/start")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    let job_id = body["job_id"].as_str().unwrap().to_string();

    // 轮询直到 completed（最多 15s）
    let mut final_body = Value::Null;
    for _ in 0..150 {
        let res = app
            .clone()
            .oneshot(auth(
                Request::get(format!("/admin/library/scan/{job_id}"))
                    .body(Body::empty())
                    .unwrap(),
                &token,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let b = json_body(res).await;
        if b["status"] == "completed" || b["status"] == "failed" {
            final_body = b;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        final_body["status"], "completed",
        "扫描 job 应完成：{final_body}"
    );
    assert_eq!(final_body["summary"]["media"], 1, "应扫到 1 个媒体");

    // 不存在的 job → 404
    let res = app
        .oneshot(auth(
            Request::get("/admin/library/scan/00000000-0000-0000-0000-000000000000")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&lib);
}

// ---------------------------------------------------------------------------
// 2. watch 端点闭环：start → status(running) → 停止 → status(stopped)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn watch_endpoint_lifecycle() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let lib = make_library("http://127.0.0.1:9100/watch-movie.mp4");

    let app = router(state.clone());

    // 初始未运行
    let res = app
        .clone()
        .oneshot(auth(
            Request::get("/admin/library/watch")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_body(res).await["running"], json!(false));

    // 启动（指定 roots）
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/library/watch/start")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "roots": [lib.display().to_string()] }).to_string(),
                ))
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    assert_eq!(body["watching"].as_array().unwrap().len(), 1, "{body}");
    assert!(body["failed"].as_array().unwrap().is_empty());

    // 运行中
    let res = app
        .clone()
        .oneshot(auth(
            Request::get("/admin/library/watch")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(json_body(res).await["running"], json!(true));

    // 停止
    let res = app
        .clone()
        .oneshot(auth(
            Request::delete("/admin/library/watch")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let res = app
        .oneshot(auth(
            Request::get("/admin/library/watch")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    let st = json_body(res).await;
    assert_eq!(st["running"], json!(false), "停止后 running=false");

    let _ = std::fs::remove_dir_all(&lib);
}

// ---------------------------------------------------------------------------
// 3. 元数据刮削 job：start → 轮询 completed → 未配置 TMDB key 时全部 skipped
// ---------------------------------------------------------------------------

/// 轮询 job 直到 completed / failed，返回最终响应体。
async fn poll_job_until(app: &axum::Router, token: &str, path: &str) -> Value {
    let mut final_body = Value::Null;
    for _ in 0..150 {
        let res = app
            .clone()
            .oneshot(auth(Request::get(path).body(Body::empty()).unwrap(), token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "轮询 {path} 应 200");
        let b = json_body(res).await;
        if b["status"] == "completed" || b["status"] == "failed" {
            final_body = b;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    final_body
}

#[tokio::test]
async fn scrape_job_lifecycle_without_key() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let lib = make_library("http://127.0.0.1:9100/scrape-movie.mp4");

    let app = router(state.clone());

    // 建库并扫描，产生 1 部无 tmdb_id 的电影（未配置 key，不刮削）
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/libraries")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "name": "刮削测试库", "paths": [lib.display().to_string()] })
                        .to_string(),
                ))
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let lib_id = json_body(res).await["id"].as_i64().unwrap();

    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/library/scan/start")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let scan_job = json_body(res).await["job_id"].as_str().unwrap().to_string();
    let fin = poll_job_until(&app, &token, &format!("/admin/library/scan/{scan_job}")).await;
    assert_eq!(fin["status"], "completed", "前置扫描应完成：{fin}");

    // 启动刮削（指定库，未配置 tmdb key → 全部 skipped）
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/library/scrape/start")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "library_id": lib_id, "force": false }).to_string(),
                ))
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    assert_eq!(body["kind"], "scrape");
    let job_id = body["job_id"].as_str().unwrap().to_string();

    // 轮询完成
    let fin = poll_job_until(&app, &token, &format!("/admin/library/scrape/{job_id}")).await;
    assert_eq!(fin["status"], "completed", "刮削 job 应完成：{fin}");
    assert_eq!(fin["summary"]["tmdb_configured"], json!(false));
    assert_eq!(fin["summary"]["scraped"], 0);
    assert_eq!(
        fin["summary"]["skipped"], 1,
        "未配置 key 时 1 部电影应计 skipped"
    );
    assert_eq!(fin["summary"]["failed"], 0);

    // 不存在的库 → 无候选 → skipped 0
    let res = app
        .clone()
        .oneshot(auth(
            Request::post("/admin/library/scrape/start")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "library_id": 99999 }).to_string()))
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let job_id2 = json_body(res).await["job_id"].as_str().unwrap().to_string();
    let fin2 = poll_job_until(&app, &token, &format!("/admin/library/scrape/{job_id2}")).await;
    assert_eq!(fin2["summary"]["skipped"], 0, "不存在库应无候选：{fin2}");

    // 不存在的 job → 404
    let res = app
        .oneshot(auth(
            Request::get("/admin/library/scrape/00000000-0000-0000-0000-000000000000")
                .body(Body::empty())
                .unwrap(),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&lib);
}

/// 强制刮削在流水线禁用且配置了 key 时须快速失败，不能在无人消费的队列上无限等待。
#[tokio::test]
async fn forced_scrape_fails_fast_when_pipeline_disabled_with_key() {
    let state = test_state_with(false, "test-key").await;
    let token = admin_login(&state).await;
    let lib_id = emrs_infra::stores::library_store::create_with_paths(
        &state.db,
        "刮削禁用库",
        "movies",
        &[],
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO item (type, library_id, title, scrape_status, scrape_attempts, tmdb_id) \
         VALUES ('movie', ?, 'Disabled Force', 'scraped', 3, '550')",
    )
    .bind(lib_id)
    .execute(state.db.pool())
    .await
    .unwrap();

    let app = router(state.clone());
    let (status, body) = admin_call(
        &app,
        &token,
        Request::post("/admin/library/scrape/start")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "library_id": lib_id, "force": true }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "应创建刮削 job：{body}");
    let job_id = body["job_id"].as_str().unwrap().to_string();

    let path = format!("/admin/library/scrape/{job_id}");
    let fin = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        poll_job_until(&app, &token, &path),
    )
    .await
    .expect("强制刮削不得无限等待");
    assert_eq!(fin["status"], "failed", "无消费者时应明确失败：{fin}");
    assert!(
        fin["error"]
            .as_str()
            .is_some_and(|error| error.contains("媒体流水线已禁用")),
        "错误应说明流水线禁用：{fin}"
    );

    let (scrape_status, attempts): (String, i64) =
        sqlx::query_as("SELECT scrape_status, scrape_attempts FROM item WHERE library_id = ?")
            .bind(lib_id)
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert_eq!(
        (scrape_status.as_str(), attempts),
        ("pending", 0),
        "force 重置仍应生效"
    );
}

/// 挂载点查询失败时，单库详情与缺省监听根必须返回 500，而不是假空结果。
#[tokio::test]
async fn admin_path_query_errors_surface_as_500() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let lib_id = emrs_infra::stores::library_store::create_with_paths(
        &state.db,
        "错误传播库",
        "movies",
        &[],
    )
    .await
    .unwrap();
    sqlx::query("DROP TABLE library_path")
        .execute(state.db.pool())
        .await
        .unwrap();
    let app = router(state);

    let (status, _) = admin_get(&app, &token, &format!("/admin/libraries/{lib_id}")).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "挂载点查询失败不得返回空 paths"
    );
    let (status, _) = admin_call(
        &app,
        &token,
        Request::post("/admin/library/watch/start")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "库根查询失败不得伪装为 400 无库"
    );
}

/// 以管理端 token 发请求，返回状态码与解析后的 JSON 体（无 JSON 体时为 Null）。
async fn admin_call(app: &axum::Router, token: &str, req: Request<Body>) -> (StatusCode, Value) {
    let res = app.clone().oneshot(auth(req, token)).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

/// 以管理端 token GET 指定路径，返回状态码与解析后的 JSON 体（无 JSON 体时为 Null）。
async fn admin_get(app: &axum::Router, token: &str, path: &str) -> (StatusCode, Value) {
    admin_call(app, token, Request::get(path).body(Body::empty()).unwrap()).await
}

/// 回归：单库多挂载点扫描按一个批次结算，进程重启后仍可按原 UUID 查询结果。
#[tokio::test]
async fn scan_job_batch_survives_restart() {
    let state = test_state().await;
    let token = admin_login(&state).await;
    let root_a = make_library("http://127.0.0.1:9100/mount-a.mp4");
    let root_b = make_library("http://127.0.0.1:9100/mount-b.mp4");
    // 两个挂载点各放一部不同片名的真实 STRM；复用 make_library 后改名避免同片合并。
    std::fs::rename(
        root_b.join("Movies").join("Scan Movie (2026).strm"),
        root_b.join("Movies").join("Second Movie (2026).strm"),
    )
    .unwrap();
    let app = router(state.clone());

    let (status, _) = admin_call(
        &app,
        &token,
        Request::post("/admin/libraries")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "name": "多挂载点库",
                    "paths": [root_a.display().to_string(), root_b.display().to_string()],
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "单库两个挂载点应创建成功");

    let (status, body) = admin_call(
        &app,
        &token,
        Request::post("/admin/library/scan/start")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = body["job_id"].as_str().unwrap().to_string();
    let job_path = format!("/admin/library/scan/{job_id}");
    let fin = poll_job_until(&app, &token, &job_path).await;
    assert_eq!(fin["status"], "completed", "多挂载点扫描应完成：{fin}");
    assert_eq!(fin["summary"]["media"], 2);
    assert_eq!(fin["summary"]["jobs"], 1);

    // 同一 DB、新 JobManager 的 Router 模拟重启，原 UUID 仍应查询到原结果。
    let mut restarted_state = state.clone();
    restarted_state.jobs = Arc::new(emrs_service::job::JobManager::new());
    let restarted = router(restarted_state);
    let (status, after) = admin_get(&restarted, &token, &job_path).await;
    assert_eq!(status, StatusCode::OK, "重启后应按原 UUID 查到原任务");
    assert_eq!(
        after["status"], "completed",
        "重启后任务结果应保留：{after}"
    );
    assert_eq!(after["summary"]["media"], 2);
    assert_eq!(after["summary"]["jobs"], 1);

    // 无效 / 未知任务保持原有契约：非法 UUID → 400，不存在的 UUID → 404。
    let (status, _) = admin_get(&restarted, &token, "/admin/library/scan/not-a-uuid").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "非法任务 id 应 400");
    let (status, _) = admin_get(
        &restarted,
        &token,
        "/admin/library/scan/00000000-0000-0000-0000-000000000000",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知任务 id 应 404");

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

//! HTTP 集成测试：发现层 / 三重前缀 / 认证矩阵 / 登录闭环（sqlite 内存级隔离）。
//!
//! 覆盖验收标准："客户端能发现服务器并出登录页" + 认证矩阵全命中。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use emrs_core::config::Config;
use emrs_infra::cache::MemoryCache;
use emrs_infra::db::Db;
use emrs_infra::stores::user_data_store;
use emrs_server::{AppState, router};

async fn test_state() -> AppState {
    // 独立 sqlite 临时库（原子计数器保证并发唯一；Windows 时钟粒度不够）
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("http-{n}"));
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

    // 测试用户：bcrypt
    let hash = emrs_core::auth::hash_password("pw123").unwrap();
    sqlx::query("INSERT INTO \"user\" (username, password_hash, role) VALUES (?, ?, 'admin')")
        .bind("alice")
        .bind(&hash)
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
        pipeline: Arc::new(emrs_service::importer::pipeline::Pipeline::new(
            db.clone(),
            emrs_core::config::PipelineConfig {
                enabled: false,
                ..Default::default()
            },
            String::new(),
            emrs_infra::http_client::Outbound::none(),
        )),
    }
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// 发带可选 token、可选 JSON 体的请求；不预先断言状态码，由调用方核对。
async fn send_json_request(
    app: &axum::Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        req = req.header("X-Emby-Token", token);
    }
    let body = match body {
        Some(value) => {
            req = req.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
}

/// 管理员登录（测试库中 alice 角色为 admin），返回管理会话 token。
async fn admin_token(app: &axum::Router) -> String {
    let res = send_json_request(
        app,
        "POST",
        "/admin/login",
        None,
        Some(json!({"username": "alice", "password": "pw123"})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    json_body(res).await["token"].as_str().unwrap().to_string()
}

/// 在隔离库中插入指定类型的条目并返回数值 id。
async fn insert_item(state: &AppState, item_type: &str, title: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO item (type, library_id, title) VALUES (?, 1, ?) RETURNING id")
        .bind(item_type)
        .bind(title)
        .fetch_one(state.db.pool())
        .await
        .unwrap()
}

/// 在隔离库中插入一个电影条目并返回数值 id。
async fn insert_movie(state: &AppState, title: &str) -> i64 {
    insert_item(state, "movie", title).await
}

/// 为电影插入一条本地媒体源夹具；`duration_secs` 写入 media_source.file_duration。
async fn insert_media_source(
    state: &AppState,
    item_id: i64,
    uuid: &str,
    duration_secs: Option<i64>,
) {
    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, status, protocol, path, container, \
         file_size, file_duration, metadata, chapters, created_at, updated_at) \
         VALUES (?, ?, ?, 'ok', 'file', ?, 'mkv', 10, ?, '[]', '[]', \
         '2026-01-01T00:00:00.0000000Z', '2026-01-01T00:00:00.0000000Z')",
    )
    .bind(uuid)
    .bind(item_id)
    .bind(format!("{uuid}.mkv"))
    .bind(format!("D:/ttl-fixture/{uuid}.mkv"))
    .bind(duration_secs)
    .execute(state.db.pool())
    .await
    .unwrap();
}

/// 读回真实用户进度行（无行返回 None）。
async fn user_data(state: &AppState, item_id: i64) -> Option<emrs_infra::stores::UserItemData> {
    user_data_store::get_user_data(&state.db, 1, item_id)
        .await
        .unwrap()
}

/// 读回 user_item_data 的 (last_played_date, updated_at) 原始时间。
async fn user_times(state: &AppState, item_id: i64) -> (Option<String>, String) {
    sqlx::query_as::<_, (Option<String>, String)>(
        "SELECT last_played_date, updated_at FROM user_item_data \
         WHERE user_id = 1 AND item_id = ?",
    )
    .bind(item_id)
    .fetch_one(state.db.pool())
    .await
    .unwrap()
}

/// 在测试库执行一条带单个整数参数的 SQL（夹具用）。
async fn exec_one(state: &AppState, sql: &str, arg: i64) {
    sqlx::query(sql)
        .bind(arg)
        .execute(state.db.pool())
        .await
        .unwrap();
}

/// 造一条「历史未看完」记录：有 play_count 与进度，但没有任何进程内活动。
async fn seed_history(state: &AppState, item_id: i64) {
    let sql = format!(
        "INSERT INTO user_item_data (user_id, item_id, played, play_count, playback_position_ticks, \
         last_played_date, is_favorite, created_at, updated_at) VALUES (1, {item_id}, 0, 1, 500000000, \
         '2020-01-01T00:00:00.0000000Z', 0, '2020-01-01T00:00:00.0000000Z', '2020-01-01T00:00:00.0000000Z')"
    );
    sqlx::query(&sql).execute(state.db.pool()).await.unwrap();
}

/// 构造可控时钟的活动表（TTL 500ms）：返回活动表与毫秒偏移句柄，推进偏移即过期，无需睡眠。
fn manual_activity() -> (Arc<emrs_service::activity::Activity>, Arc<AtomicU64>) {
    let shift = Arc::new(AtomicU64::new(0));
    let reader = shift.clone();
    let clock = move || Instant::now() + Duration::from_millis(reader.load(Ordering::SeqCst));
    let activity =
        emrs_service::activity::Activity::with_clock(Duration::from_millis(500), 64, clock);
    (Arc::new(activity), shift)
}

/// 已登录的测试用户：封装带 token 的请求、204 上报与会话 / 续播读取。
struct UserApi {
    app: axum::Router,
    token: String,
}

impl UserApi {
    /// 以 alice 登录该 Router，并绑定指定设备 id。
    async fn login(app: &axum::Router, device_id: &str) -> Self {
        let auth = format!(
            r#"MediaBrowser Client="Test", Device="Desktop", DeviceId="{device_id}", Version="1.0""#
        );
        let req = Request::post("/Users/AuthenticateByName")
            .header("content-type", "application/json")
            .header("X-Emby-Authorization", auth)
            .body(Body::from(
                json!({"Username": "alice", "Pw": "pw123"}).to_string(),
            ))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let token = json_body(res).await["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        Self {
            app: app.clone(),
            token,
        }
    }

    /// 发带 token 的请求（body 为 Some 时以 JSON 体发送），返回完整响应。
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("X-Emby-Token", &self.token);
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        self.app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap()
    }

    /// 以本用户 token 发请求（可选 JSON 体），返回状态码。
    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> StatusCode {
        self.request(method, path, body).await.status()
    }

    /// POST 并断言预期状态码。
    async fn expect(&self, path: &str, body: Value, expected: StatusCode) {
        let got = self.send("POST", path, Some(body)).await;
        assert_eq!(got, expected, "POST {path} 应为 {expected}，实际 {got}");
    }

    /// GET 并断言 200 后解析 JSON。
    async fn get(&self, path: &str) -> Value {
        let res = self.request("GET", path, None).await;
        assert_eq!(res.status(), StatusCode::OK, "GET {path} 应返回 200");
        json_body(res).await
    }

    /// 以 204 上报 `/Sessions/Playing{end}`（end 为空 / `/Progress` / `/Stopped`）。
    async fn report(&self, end: &str, body: Value) {
        let path = format!("/Sessions/Playing{end}");
        self.expect(&path, body, StatusCode::NO_CONTENT).await;
    }

    /// 上报 Playing（开始播放）。
    async fn playing(&self, item: &str) {
        self.report("", json!({"ItemId": item})).await;
    }

    /// 上报 Progress。
    async fn progress(&self, body: Value) {
        self.report("/Progress", body).await;
    }

    /// 上报 Stopped。
    async fn stopped(&self, body: Value) {
        self.report("/Stopped", body).await;
    }

    /// GET /Sessions 的会话条目数组。
    async fn sessions(&self) -> Vec<Value> {
        self.get("/Sessions").await.as_array().unwrap().clone()
    }

    /// 续播列表的条目 id 序列。
    async fn resume(&self) -> Vec<String> {
        let v = self.get("/Users/1/Items/Resume").await;
        v["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["Id"].as_str().unwrap().to_string())
            .collect()
    }
}

// ---------- 公开发现层 ----------

#[tokio::test]
async fn discovery_layer_public() {
    let state = test_state().await;
    let app = router(state);

    // System/Info/Public：匿名 200 + 关键字段
    let res = app
        .clone()
        .oneshot(
            Request::get("/System/Info/Public")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["Id"], "test-server");
    assert_eq!(v["ServerName"], "emrs-test");
    assert!(v["Version"].as_str().is_some());

    // Ping：文本
    let res = app
        .clone()
        .oneshot(Request::get("/System/Ping").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Users/Public：空数组
    let res = app
        .clone()
        .oneshot(Request::get("/Users/Public").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v = json_body(res).await;
    assert!(v.as_array().unwrap().is_empty());

    // /web：HTML stub
    let res = app
        .clone()
        .oneshot(Request::get("/web").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    // / → /web 重定向（3xx 即可，客户端会跟到 stub）
    let res = app
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(
        res.status().is_redirection(),
        "期望 3xx，实际 {}",
        res.status()
    );
    assert_eq!(res.headers().get("location").unwrap(), "/web");

    // /admin：管理后台 HTML 页面（含登录入口与数据 API 引用）
    let res = app
        .oneshot(Request::get("/admin").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("emrs · 管理后台"));
    assert!(html.contains("/admin/login"));
}

#[tokio::test]
async fn triple_prefix_mount() {
    let state = test_state().await;
    let app = router(state);

    for prefix in ["", "/emby", "/emby/emby"] {
        let res = app
            .clone()
            .oneshot(
                Request::get(format!("{prefix}/System/Info/Public"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "前缀 {prefix} 失败");
        let v = json_body(res).await;
        assert_eq!(v["Id"], "test-server");
    }
}

// ---------- 认证矩阵 ----------

#[tokio::test]
async fn auth_matrix() {
    let state = test_state().await;
    let app = router(state);

    // 1. 无 token：System/Info 属匿名兼容读 → 200
    let res = app
        .clone()
        .oneshot(Request::get("/System/Info").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 2. 无 token：匿名兼容读 /Sessions → 200 空数组
    let res = app
        .clone()
        .oneshot(Request::get("/Sessions").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert!(v.as_array().unwrap().is_empty());

    let res = app
        .clone()
        .oneshot(
            Request::get("/emby/Items/Counts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 3. master API key → 200
    let res = app
        .clone()
        .oneshot(
            Request::get("/System/Info")
                .header("X-Emby-Token", "master-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert!(v["ServerName"].as_str().is_some());

    // 4. 伪造 token + 非兼容读路径（/Genres）→ 401
    let res = app
        .clone()
        .oneshot(
            Request::get("/Genres")
                .header("X-Emby-Token", "not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 4b. 无 token + 非兼容读路径 → 401
    let res = app
        .clone()
        .oneshot(Request::get("/Genres").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 5. Bearer 头 + api_key query 均可
    let res = app
        .clone()
        .oneshot(
            Request::get("/System/Info?api_key=master-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn sessions_and_stubs() {
    let state = test_state().await;
    let app = router(state);

    let res = app
        .clone()
        .oneshot(
            Request::get("/Genres")
                .header("X-Emby-Token", "master-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["TotalRecordCount"], 0);

    let res = app
        .clone()
        .oneshot(
            Request::post("/emby/Sessions/Capabilities/Full")
                .header("X-Emby-Token", "master-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let res = app
        .oneshot(
            Request::post("/Sessions/Playing/Progress")
                .header("X-Emby-Token", "master-key-1")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

// ---------- 真实用户进度 / 活跃会话 ----------

/// 真实进度上报：缺失/非法/负 PositionTicks 不清零，明示 0 生效；Failed 停止不覆盖进度但结束会话，
/// 无位置停止只结束会话；80% 终态判定精确且不因乘法溢出失败。
#[tokio::test]
async fn progress_report_semantics_preserve_and_complete_safely() {
    let state = test_state().await;
    let movie = insert_movie(&state, "Progress Movie").await;
    let huge = insert_movie(&state, "Huge Runtime").await;
    let (item, huge_item) = (format!("i-{movie}"), format!("i-{huge}"));
    let app = router(state.clone());
    let api = UserApi::login(&app, "progress-device").await;

    // 开播：play_count+1，并记录 last_played_date（实际播放时间）。
    api.playing(&item).await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!((ud.play_count, ud.last_played_date.is_some()), (1, true));
    // 合法进度保留 ticks，并作为近期活跃会话出现（会话 DTO 结构不变）。
    let ticks = 6_000_000_000_i64;
    let body = |ticks: i64| json!({"ItemId": &item, "PositionTicks": ticks});
    api.progress(body(ticks)).await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!(ud.playback_position_ticks, Some(ticks));
    let sessions = api.sessions().await;
    assert_eq!(sessions.len(), 1);
    let first = &sessions[0];
    assert_eq!(first["NowPlayingItem"]["Id"].as_str(), Some(item.as_str()));
    assert_eq!(first["PlayState"]["PositionTicks"].as_i64(), Some(ticks));
    assert_eq!(first["DeviceId"].as_str(), Some("progress-device"));
    // 缺失 / 非法 / 负 PositionTicks：204 兼容，但不覆盖已有进度。
    let mut bad = vec![json!({"ItemId": &item})];
    for v in [json!(null), json!("bad"), json!(12.5), json!(-1)] {
        bad.push(json!({"ItemId": &item, "PositionTicks": v}));
    }
    for body in bad {
        api.progress(body).await;
        let ud = user_data(&state, movie).await.unwrap();
        assert_eq!(ud.playback_position_ticks, Some(ticks));
    }
    // 明示 0：尊重客户端从头播放。
    api.progress(body(0)).await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!((ud.playback_position_ticks, ud.played), (Some(0), 0));
    // Failed 停止：立即结束会话，但不覆盖进度/已看。
    let ticks = 9_000_000_000_i64;
    api.progress(body(ticks)).await;
    assert_eq!(api.sessions().await.len(), 1);
    api.stopped(json!({"ItemId": &item, "Failed": true, "PositionTicks": 0}))
        .await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!((ud.playback_position_ticks, ud.played), (Some(ticks), 0));
    assert!(api.sessions().await.is_empty());
    // 停止缺少位置：只结束活动，不改写进度。
    api.playing(&item).await;
    api.progress(body(ticks)).await;
    api.stopped(json!({"ItemId": &item})).await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!(ud.playback_position_ticks, Some(ticks));
    assert!(api.sessions().await.is_empty());
    // 80% 终态：799/1000 未看完，800/1000 看完；极大时长不因乘法溢出失败或 panic。
    let stop = |ticks: i64, runtime: i64, id: &str| json!({"ItemId": id, "PositionTicks": ticks, "RunTimeTicks": runtime});
    let runtime = 10_000_000_000_i64;
    api.stopped(stop(7_990_000_000, runtime, &item)).await;
    assert_eq!(user_data(&state, movie).await.unwrap().played, 0);
    api.stopped(stop(8_000_000_000, runtime, &item)).await;
    let ud = user_data(&state, movie).await.unwrap();
    assert_eq!(ud.played, 1);
    assert_eq!(ud.playback_position_ticks, Some(8_000_000_000));
    api.playing(&huge_item).await;
    api.stopped(stop(i64::MAX, i64::MAX, &huge_item)).await;
    assert_eq!(user_data(&state, huge).await.unwrap().played, 1);
}

/// 收藏切换不是播放活动：不得改变续播顺序，也不得补写/改动旧记录时间为空的行。
#[tokio::test]
async fn favorite_toggle_does_not_disturb_resume_order() {
    let state = test_state().await;
    let a = insert_movie(&state, "Resume A").await;
    let b = insert_movie(&state, "Resume B").await;
    let (item_a, item_b) = (format!("i-{a}"), format!("i-{b}"));
    let app = router(state.clone());
    let api = UserApi::login(&app, "favorite-device").await;
    let path = format!("/Users/1/FavoriteItems/{item_a}");

    // 固定夹具：A 最后播放早于 B，但 A 的 updated_at 有意晚于 B；
    // 续播按 last_played_date 排序应为 B、A（若误用 updated_at 会得到 A、B）。
    api.playing(&item_b).await;
    api.playing(&item_a).await;
    let sql = "UPDATE user_item_data \
               SET last_played_date = '2024-01-01T00:00:00.0000000Z', \
                   updated_at = '2025-01-02T00:00:00.0000000Z' \
               WHERE user_id = 1 AND item_id = ?";
    exec_one(&state, sql, a).await;
    let sql = "UPDATE user_item_data \
               SET last_played_date = '2024-01-02T00:00:00.0000000Z', \
                   updated_at = '2025-01-01T00:00:00.0000000Z' \
               WHERE user_id = 1 AND item_id = ?";
    exec_one(&state, sql, b).await;
    assert_eq!(
        api.resume().await,
        vec![item_b.clone(), item_a.clone()],
        "续播应按 last_played_date 排序为 B、A"
    );

    // 收藏 / 取消收藏 A：顺序仍按原播放时间，且不得改动播放时间列。
    let original = user_times(&state, a).await;
    for (method, body) in [("POST", Some(json!({}))), ("DELETE", None)] {
        assert_eq!(api.send(method, &path, body).await, StatusCode::OK);
        assert_eq!(
            api.resume().await,
            vec![item_b.clone(), item_a.clone()],
            "{method} 收藏不得改变续播顺序"
        );
        assert_eq!(
            user_times(&state, a).await,
            original,
            "{method} 收藏不得改动播放时间"
        );
    }

    // 旧记录 last_played_date 为空：回退 updated_at（另设较早时间）；收藏不得改排序或补写播放时间。
    let sql = "UPDATE user_item_data \
               SET last_played_date = NULL, updated_at = '2023-12-31T00:00:00.0000000Z' \
               WHERE user_id = 1 AND item_id = ?";
    exec_one(&state, sql, a).await;
    let legacy = user_times(&state, a).await;
    assert_eq!(legacy.0, None);
    assert_eq!(
        api.send("POST", &path, Some(json!({}))).await,
        StatusCode::OK
    );
    assert_eq!(
        api.resume().await,
        vec![item_b.clone(), item_a.clone()],
        "旧记录回退 updated_at 后顺序仍为 B、A"
    );
    assert_eq!(
        user_times(&state, a).await,
        legacy,
        "收藏不得改写旧记录播放时间"
    );
}

/// 无效收藏 ID（前缀非法或条目不存在）回 404，不往 user_item_data 写悬空行。
#[tokio::test]
async fn invalid_favorite_id_does_not_write_dangling_row() {
    let state = test_state().await;
    let app = router(state.clone());
    let api = UserApi::login(&app, "favorite-invalid-device").await;

    for raw in ["i-999999", "999999", "x-1", "i-abc"] {
        let path = format!("/Users/1/FavoriteItems/{raw}");
        let status = api.send("POST", &path, Some(json!({}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let delete = format!("{path}/Delete");
        let status = api.send("POST", &delete, Some(json!({}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_item_data")
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0, "无效收藏 ID 不得写悬空行");
}

/// `/Sessions` 只展示当前用户、当前设备真实活跃的上报，不展示历史未完成条目；
/// 无效/失败的上报不创建活动，同一用户不同设备的同一活动互不覆盖；
/// 活动超过 TTL 未续期自动淘汰（可控时钟推进，不睡眠），再 Progress 续期后恢复。
#[tokio::test]
async fn sessions_only_show_active_reports_per_device() {
    let state = test_state().await;
    let active = insert_movie(&state, "Active Movie").await;
    let historical = insert_movie(&state, "Historical Movie").await;
    let (item, old_item) = (format!("i-{active}"), format!("i-{historical}"));
    seed_history(&state, historical).await;
    let app = router(state.clone());
    let mut a = UserApi::login(&app, "device-a").await;
    let mut b = UserApi::login(&app, "device-b").await;
    let (activity, shift) = manual_activity();
    let short: axum::Router = emrs_server::routes::sessions::authenticated_with_activity(activity)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            emrs_server::middleware::auth_guard,
        ))
        .with_state(state.clone());
    a.app = short.clone();
    b.app = short;

    // 只有历史未完成条目时不显示（匿名兼容空列表由 auth_matrix 覆盖）。
    assert!(a.sessions().await.is_empty(), "历史未完成条目不应出现");

    // 缺失/负位置的 Progress 与 Failed Progress：不写库、不创建活动 → 仍无会话。
    for body in [
        json!({"ItemId": &old_item}),
        json!({"ItemId": &old_item, "PositionTicks": -1}),
        json!({"ItemId": &old_item, "PositionTicks": 1_000_000_000_i64, "Failed": true}),
    ] {
        a.progress(body).await;
        assert!(a.sessions().await.is_empty(), "无效 Progress 不得创建活动");
    }

    // 真实 Playing+Progress 后只显示当前设备的活动。
    let ticks = 1_000_000_000_i64;
    a.playing(&item).await;
    a.progress(json!({"ItemId": &item, "PositionTicks": ticks}))
        .await;
    let sessions = a.sessions().await;
    assert_eq!(sessions.len(), 1);
    let first = &sessions[0];
    assert_eq!(first["NowPlayingItem"]["Id"].as_str(), Some(item.as_str()));
    assert_eq!(first["DeviceId"].as_str(), Some("device-a"));
    assert!(b.sessions().await.is_empty(), "另一设备看不到本设备的活动");

    // 同一用户另一设备播放同一条目：各自独立；A 停止只移除 A 的会话（B 仍活跃）。
    b.playing(&item).await;
    assert_eq!(b.sessions().await.len(), 1);
    a.stopped(json!({"ItemId": &item})).await;
    assert!(a.sessions().await.is_empty(), "Stopped 的会话立即移除");
    assert_eq!(b.sessions().await.len(), 1, "另一设备的活动不受影响");
    b.stopped(json!({"ItemId": &item})).await;
    assert!(b.sessions().await.is_empty());
    // 超过 TTL 未续期自动淘汰；再次 Progress 续期后恢复可见。
    a.playing(&item).await;
    let progress = json!({"ItemId": &item, "PositionTicks": ticks});
    a.progress(progress.clone()).await;
    assert_eq!(a.sessions().await.len(), 1, "TTL 内应显示近期活动");
    shift.fetch_add(501, Ordering::SeqCst);
    assert!(a.sessions().await.is_empty(), "超过 TTL 未续期应自动淘汰");
    a.progress(progress).await;
    assert_eq!(a.sessions().await.len(), 1, "续期后应恢复可见");
}

/// `/Sessions` 按活动 id 精确批取电影/单集：刚开播、0 进度也显示，且不会被 25 条历史未看完
/// 挤出前 20；非电影/单集类型的活动不返回。
#[tokio::test]
async fn sessions_query_active_ids_regardless_of_history() {
    let state = test_state().await;
    let fresh = insert_movie(&state, "Fresh Movie").await;
    let episode = insert_item(&state, "episode", "Fresh Episode").await;
    let series = insert_item(&state, "series", "Active Series").await;
    let (fresh_id, ep_id) = (format!("i-{fresh}"), format!("i-{episode}"));
    let app = router(state.clone());
    let api = UserApi::login(&app, "fresh-device").await;

    // 刚开播、0 进度：Playing 后即应显示，PlayState.PositionTicks 为 0。
    api.playing(&fresh_id).await;
    let sessions = api.sessions().await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0]["NowPlayingItem"]["Id"].as_str(),
        Some(fresh_id.as_str())
    );
    assert_eq!(sessions[0]["PlayState"]["PositionTicks"].as_i64(), Some(0));

    // 单集同样按活动返回；series 虽活跃但不在 movie/episode 类型内 → 不显示。
    api.playing(&ep_id).await;
    api.playing(&format!("i-{series}")).await;
    let sessions = api.sessions().await;
    let ids: Vec<&str> = sessions
        .iter()
        .map(|s| s["NowPlayingItem"]["Id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&fresh_id.as_str()) && ids.contains(&ep_id.as_str()));

    // 25 条更新时间更晚的历史未看完电影：旧的「历史 LIMIT 20 再过滤」会把活跃条目挤出。
    api.progress(json!({"ItemId": &fresh_id, "PositionTicks": 1_000_000_000_i64}))
        .await;
    for i in 0..25 {
        let id = insert_movie(&state, &format!("History {i}")).await;
        seed_history(&state, id).await;
    }
    let sql =
        "UPDATE user_item_data SET updated_at = '2030-01-01T00:00:00.0000000Z' WHERE item_id != ?";
    exec_one(&state, sql, fresh).await;
    let sessions = api.sessions().await;
    let ids: Vec<&str> = sessions
        .iter()
        .map(|s| s["NowPlayingItem"]["Id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "历史超过 20 条不能挤掉活跃条目: {ids:?}");
    assert!(ids.contains(&fresh_id.as_str()) && ids.contains(&ep_id.as_str()));
    let fresh_session = sessions
        .iter()
        .find(|s| s["NowPlayingItem"]["Id"].as_str() == Some(fresh_id.as_str()))
        .unwrap();
    assert_eq!(
        fresh_session["PlayState"]["PositionTicks"].as_i64(),
        Some(1_000_000_000)
    );
}

/// 真实存储写入失败回 500 且不得把失败上报标为活跃；无位置停止不写库仍回 204。
#[tokio::test]
async fn write_errors_do_not_activate_sessions_and_noop_stop_stays_204() {
    let state = test_state().await;
    let movie = insert_movie(&state, "Broken Store").await;
    let item = format!("i-{movie}");
    // 历史未看完记录是 /Sessions 的数据库候选，但尚无真实活动。
    seed_history(&state, movie).await;
    let app = router(state.clone());
    let api = UserApi::login(&app, "write-error-device").await;
    assert!(api.sessions().await.is_empty());
    // 注入真实存储写入错误：user_item_data 写入全部 ABORT，读取仍可用。
    for op in ["INSERT", "UPDATE"] {
        let sql = format!(
            "CREATE TRIGGER fail_uid_{op} BEFORE {op} ON user_item_data \
             BEGIN SELECT RAISE(ABORT, 'injected'); END"
        );
        sqlx::query(&sql).execute(state.db.pool()).await.unwrap();
    }
    let ticks = 10_000_000_i64;
    let progress = json!({"ItemId": &item, "PositionTicks": ticks});
    for end in ["", "/Progress", "/Stopped"] {
        let body = if end.is_empty() {
            json!({"ItemId": &item})
        } else {
            progress.clone()
        };
        let path = format!("/Sessions/Playing{end}");
        api.expect(&path, body, StatusCode::INTERNAL_SERVER_ERROR)
            .await;
        assert!(api.sessions().await.is_empty(), "{end} 写入失败不得活跃");
    }
    // 缺失位置停止不做写入，仍是兼容的 204。
    api.stopped(json!({"ItemId": &item})).await;
}

// ---------- 登录闭环 ----------

#[tokio::test]
async fn login_roundtrip() {
    let state = test_state().await;
    let app = router(state);

    // 1. 缺 X-Emby-Authorization → 401
    let res = app
        .clone()
        .oneshot(
            Request::post("/Users/AuthenticateByName")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"Username":"alice","Pw":"pw123"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 2. 正常登录（Pw 大写 + device 头）
    let res = app
        .clone()
        .oneshot(
            Request::post("/emby/Users/AuthenticateByName")
                .header("content-type", "application/json")
                .header(
                    "X-Emby-Authorization",
                    r#"MediaBrowser Client="Infuse", Device="iPhone", DeviceId="dev-1", Version="7.8""#,
                )
                .body(Body::from(r#"{"Username":"alice","Pw":"pw123"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    let token = v["AccessToken"].as_str().unwrap().to_string();
    assert!(!token.is_empty());
    assert_eq!(v["User"]["Name"], "alice");
    assert_eq!(v["User"]["Policy"]["IsAdministrator"], true);
    assert_eq!(v["SessionInfo"]["DeviceId"], "dev-1");

    // 3. token 访问认证端点
    let res = app
        .clone()
        .oneshot(
            Request::get("/Users/Me")
                .header("X-Emby-Token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["Name"], "alice");

    // 4. Users/{id}
    let user_id = v["Id"].as_str().unwrap().to_string();
    let res = app
        .clone()
        .oneshot(
            Request::get(format!("/emby/Users/{user_id}"))
                .header("X-Emby-Token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 5. 错误密码 → 401
    let res = app
        .clone()
        .oneshot(
            Request::post("/Users/AuthenticateByName")
                .header("content-type", "application/json")
                .header(
                    "X-Emby-Authorization",
                    r#"MediaBrowser Client="Infuse", Device="iPhone", DeviceId="dev-1", Version="7.8""#,
                )
                .body(Body::from(r#"{"Username":"alice","Pw":"wrong"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn security_headers_present() {
    let state = test_state().await;
    let app = router(state);
    let res = app
        .oneshot(Request::get("/System/Ping").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let h = res.headers();
    assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(h.get("x-frame-options").unwrap(), "DENY");
    assert!(h.get("content-security-policy").is_some());
}

// ---------- Admin 仅根级挂载 / 管理设置 / 签票 TTL ----------

#[tokio::test]
async fn admin_routes_are_root_only_and_keep_auth() {
    let state = test_state().await;
    let app = router(state);

    // 登录仍公开，且只挂在根级。
    let res = send_json_request(
        &app,
        "POST",
        "/admin/login",
        None,
        Some(json!({"username": "alice", "password": "pw123"})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let token = json_body(res).await["token"].as_str().unwrap().to_string();

    // 管理页面只在根级可达。
    for path in ["/admin", "/admin/", "/admin/index.html"] {
        let res = send_json_request(&app, "GET", path, None, None).await;
        assert_eq!(res.status(), StatusCode::OK, "{path} 应返回管理后台页面");
    }
    // 管理 JSON API 保留 authGuard：无 token 401，带管理 token 200。
    let res = send_json_request(&app, "GET", "/admin/settings", None, None).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let res = send_json_request(&app, "GET", "/admin/settings", Some(&token), None).await;
    assert_eq!(res.status(), StatusCode::OK);

    // 管理页面、登录与 JSON API 均不参与 Emby 三重前缀。
    for prefix in ["/emby", "/emby/emby"] {
        for path in [
            format!("{prefix}/admin"),
            format!("{prefix}/admin/"),
            format!("{prefix}/admin/index.html"),
        ] {
            // 带上有效管理 token，越过该前缀既有鉴权兜底后仍是 404（路由确实未挂载）。
            let res = send_json_request(&app, "GET", &path, Some(&token), None).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path} 不应存在");
        }
        let res = send_json_request(
            &app,
            "POST",
            &format!("{prefix}/admin/login"),
            Some(&token),
            Some(json!({"username": "alice", "password": "pw123"})),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "{prefix}/admin/login 不应存在"
        );
        let res = send_json_request(
            &app,
            "GET",
            &format!("{prefix}/admin/settings"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "{prefix}/admin/settings 不应存在"
        );
        // 对照：Emby API 仍三前缀可达。
        let res = send_json_request(
            &app,
            "GET",
            &format!("{prefix}/System/Info/Public"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "{prefix} 的 Emby API 应仍可达"
        );
    }
}

#[tokio::test]
async fn admin_settings_put_is_incremental_and_deletes_with_null() {
    let state = test_state().await;
    let app = router(state);
    let token = admin_token(&app).await;

    // 首次写入 4 个键。
    let res = send_json_request(
        &app,
        "PUT",
        "/admin/settings",
        Some(&token),
        Some(json!({"keep": "old", "change": "old", "remove": "gone", "empty": ""})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["updated"], 4);
    assert_eq!(v["deleted"], 0);

    // 增量补丁：只改 change、显式 null 删 remove、added 写空串；未列出的键保留。
    let res = send_json_request(
        &app,
        "PUT",
        "/admin/settings",
        Some(&token),
        Some(json!({"change": "new", "remove": null, "added": ""})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["updated"], 2);
    assert_eq!(v["deleted"], 1);

    let res = send_json_request(&app, "GET", "/admin/settings", Some(&token), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let settings = json_body(res).await["settings"].clone();
    assert_eq!(
        settings,
        json!({"added": "", "change": "new", "empty": "", "keep": "old"}),
        "补丁不得清除未列出的键，显式 null 删除的键不应再出现"
    );

    // 删除不存在的键：删除计数为 0，其余数据不变。
    let res = send_json_request(
        &app,
        "PUT",
        "/admin/settings",
        Some(&token),
        Some(json!({"missing": null})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["updated"], 0);
    assert_eq!(v["deleted"], 0);
    let res = send_json_request(&app, "GET", "/admin/settings", Some(&token), None).await;
    assert_eq!(json_body(res).await["settings"], settings);
}

/// `playback.ticket_ttl_secs` 经条目详情与 PlaybackInfo 的共同签票路径生效：
/// 正数为下限；已知媒体时长 + 1h 不截断；非法值 0 回退默认 6h。
#[tokio::test]
async fn playback_ticket_ttl_config_reaches_detail_and_playback_info() {
    use std::time::{SystemTime, UNIX_EPOCH};

    use emrs_core::playback::PLAYBACK_TICKET_TTL;
    use emrs_core::playback::ticket::verify_ticket;

    const SIGNING_KEY: &str = "emrs_signing_key";
    let state = test_state().await;
    let unknown = insert_movie(&state, "TTL Unknown").await;
    insert_media_source(
        &state,
        unknown,
        "00000000-0000-4000-8000-000000000053",
        None,
    )
    .await;
    let long = insert_movie(&state, "TTL Long").await;
    insert_media_source(
        &state,
        long,
        "00000000-0000-4000-8000-000000000054",
        Some(7200),
    )
    .await;

    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let app_with_ttl = |ttl: i64| {
        let mut state = state.clone();
        let mut cfg = (*state.cfg).clone();
        cfg.playback.ticket_ttl_secs = ttl;
        state.cfg = Arc::new(cfg);
        router(state)
    };
    let assert_ticket_ttl = |label: &str, body: &Value, before: u64, after: u64, expected: u64| {
        let sources = body["MediaSources"].as_array().expect("应有 MediaSources");
        assert!(!sources.is_empty(), "{label} 应至少返回一个媒体源");
        for source in sources {
            let url = source["DirectStreamUrl"].as_str().unwrap();
            let ticket = url
                .strip_prefix("/s/")
                .unwrap_or_else(|| panic!("{label} 的 DirectStreamUrl 应为 /s/{{ticket}}: {url}"));
            let claims = verify_ticket(ticket, SIGNING_KEY.as_bytes()).unwrap();
            assert!(
                (before + expected..=after + expected).contains(&claims.exp),
                "{label} 票据有效期应为 {expected}s，实际 exp-now≈{}",
                claims.exp.saturating_sub(before)
            );
        }
    };

    // 1) 指定正数 120s：未知时长来源的两条路径票据都以它为有效期。
    let app = app_with_ttl(120);
    let api = UserApi::login(&app, "dev-ttl").await;
    let before = now();
    let detail = api.get(&format!("/Users/1/Items/i-{unknown}")).await;
    let playback = api.get(&format!("/Items/i-{unknown}/PlaybackInfo")).await;
    let after = now();
    assert_ticket_ttl("详情", &detail, before, after, 120);
    assert_ticket_ttl("PlaybackInfo", &playback, before, after, 120);

    // 2) 同一 120s 下限遇到已知 2h 时长：两条路径都取 7200 + 3600 = 10800s，不截断。
    let app = app_with_ttl(120);
    let api = UserApi::login(&app, "dev-ttl").await;
    let before = now();
    let detail = api.get(&format!("/Users/1/Items/i-{long}")).await;
    let playback = api.get(&format!("/Items/i-{long}/PlaybackInfo")).await;
    let after = now();
    assert_ticket_ttl("详情", &detail, before, after, 10_800);
    assert_ticket_ttl("PlaybackInfo", &playback, before, after, 10_800);

    // 3) 非法值 0：详情与 PlaybackInfo 均回退默认 6h。
    let app = app_with_ttl(0);
    let api = UserApi::login(&app, "dev-ttl").await;
    let before = now();
    let detail = api.get(&format!("/Users/1/Items/i-{unknown}")).await;
    let playback = api.get(&format!("/Items/i-{unknown}/PlaybackInfo")).await;
    let after = now();
    let default = PLAYBACK_TICKET_TTL.as_secs();
    assert_ticket_ttl("详情", &detail, before, after, default);
    assert_ticket_ttl("PlaybackInfo", &playback, before, after, default);
}

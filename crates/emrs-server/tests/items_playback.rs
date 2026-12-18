//! 集成测试：STRM 导入 → `/Users/{uid}/Items*` 浏览 → PlaybackInfo → 票据/直链 307 → 进度 → 续看闭环。
//!
//! 验收标准："导入样例目录后首页有数据、真实播放可跑、续看位置保存"。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use emrs_core::config::Config;
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::cache::MemoryCache;
use emrs_infra::db::Db;
use emrs_infra::stores::item_store;
use emrs_server::{AppState, router};
use emrs_service::importer::Importer;

const API_KEY: &str = "master-key-1";

/// 构建隔离的测试 AppState：临时 SQLite、alice 用户，并禁用 strm 后台探测（测试不触网）。
async fn test_state() -> AppState {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("items-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );

    let cfg = Config {
        emby: emrs_core::config::EmbyConfig {
            server_id: "test-server".into(),
            server_name: "emrs-items".into(),
            api_key: API_KEY.into(),
        },
        storage: emrs_core::config::StorageConfig {
            dsn,
            max_connections: 4,
        },
        playback: emrs_core::config::PlaybackConfig {
            signing_key: Some("test-signing-key".into()),
            strm_probe_backfill: false,
            ..Default::default()
        },
        ..Config::default()
    };
    let db = Db::connect(&cfg.storage).await.unwrap();
    db.migrate().await.unwrap();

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
        cfg: Arc::new(cfg.clone()),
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

/// 构建样例 STRM 库：1 部电影 + 1 部剧 2 集。
fn sample_library() -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = emrs_infra::test_support::temp_dir(&format!("items-lib-{n}"));

    let movies = root.join("MediaLib").join("Movies");
    let s01 = root
        .join("MediaLib")
        .join("Shows")
        .join("Test Show")
        .join("Season 01");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::create_dir_all(&s01).unwrap();

    std::fs::write(
        movies.join("Big Buck Bunny (2008).strm"),
        "# 直链电影\nhttps://cdn.example.com/bbb-2008.mp4\n",
    )
    .unwrap();
    std::fs::write(
        s01.join("S01E01.strm"),
        "https://cdn.example.com/test-show-e1.mp4\n",
    )
    .unwrap();
    std::fs::write(
        s01.join("S01E02.strm"),
        "https://cdn.example.com/test-show-e2.mp4\n",
    )
    .unwrap();
    root.join("MediaLib")
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn auth_get(path: &str) -> Request<Body> {
    Request::get(path)
        .header("X-Emby-Token", API_KEY)
        .body(Body::empty())
        .unwrap()
}

/// 以真实用户 token 发 GET 请求（浏览、续看、收藏等按用户身份读取）。
fn user_get(path: &str, token: &str) -> Request<Body> {
    Request::get(path)
        .header("X-Emby-Token", token)
        .body(Body::empty())
        .unwrap()
}

/// 以真实用户 token 发 JSON POST 请求（开播/进度/收藏/已看等写操作）。
fn user_post(path: &str, body: Value, token: &str) -> Request<Body> {
    Request::post(path)
        .header("X-Emby-Token", token)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// 登录 alice 拿用户 token（进度/续看按真实用户身份走）。
async fn login_token(app: &axum::Router) -> String {
    let req = Request::post("/Users/AuthenticateByName")
        .header("content-type", "application/json")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="Infuse", Device="iPhone", DeviceId="items-test", Version="7.8""#,
        )
        .body(Body::from(
            serde_json::json!({"Username": "alice", "Pw": "pw123"}).to_string(),
        ))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    v["AccessToken"].as_str().unwrap().to_string()
}

/// 断言 ItemId 为 `i-{正整数}` 并返回其数值；错误信息带原始 ID。
fn item_id_num(raw: &str) -> u64 {
    raw.strip_prefix("i-")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| panic!("ItemId 应为 i-{{正整数}}: {raw}"))
}

/// 以真实用户 token GET 某路径，断言 200 并解析 JSON；错误信息带请求路径。
async fn get_json(app: &axum::Router, path: &str, token: &str) -> Value {
    let res = app.clone().oneshot(user_get(path, token)).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {path} 应返回 200，实际 {status}"
    );
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("GET {path} 响应不是合法 JSON: {e}"))
}

/// 以真实用户 token POST JSON，断言期望状态并解析 JSON（204 空响应体返回 Null）。
/// 错误信息带请求路径。
async fn post_json(
    app: &axum::Router,
    path: &str,
    body: Value,
    token: &str,
    expected: StatusCode,
) -> Value {
    let res = app
        .clone()
        .oneshot(user_post(path, body, token))
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status, expected,
        "POST {path} 应返回 {expected}，实际 {status}"
    );
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("POST {path} 响应不是合法 JSON: {e}"))
}

/// 全链路：导入 → 列表 → 详情/季/集 → PlaybackInfo → 票据/直链 307 → 进度 → Resume → Stopped → NextUp → 收藏。
///
/// 验收面为当前 Emby HTTP 路由：`/Users/{uid}/Items*`、带 `i-` 前缀的 ItemId、短票据 `/s/{ticket}`
/// 与 307 跳转；上报与用户态读取使用真实用户登录 token。
#[tokio::test]
async fn full_pipeline() {
    let state = test_state().await;

    // ---- 导入 ----
    let lib = sample_library();
    let importer = Importer::new(state.db.clone());
    let stats = importer.scan(&lib).await.expect("导入失败");
    assert_eq!(stats.movies, 1, "应导入 1 部电影");
    assert_eq!(
        stats.episodes, 2,
        "应导入 2 集（S01E01/S01E02 各一集，集号不互相覆盖）"
    );
    assert_eq!(stats.errors, 0, "不应有导入错误");

    let app = router(state.clone());
    let token = login_token(&app).await;

    // ---- Movie / Series 列表 ----
    let v = get_json(&app, "/Users/1/Items?IncludeItemTypes=Movie", &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    let movie_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    item_id_num(&movie_id);
    assert_eq!(v["Items"][0]["Type"], "Movie");
    // 文件名解析剥离年份标记，标题为清洗后的 "Big Buck Bunny"
    assert_eq!(v["Items"][0]["Name"], "Big Buck Bunny");

    let v = get_json(&app, "/Users/1/Items?IncludeItemTypes=Series", &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    let series_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    item_id_num(&series_id);
    assert_eq!(v["Items"][0]["Name"], "Test Show");

    // ---- 详情（Movie / Series）：当前路由为 /Users/{uid}/Items/{id} ----
    let v = get_json(&app, &format!("/Users/1/Items/{movie_id}"), &token).await;
    assert_eq!(v["Type"], "Movie");
    assert_eq!(v["Id"].as_str(), Some(movie_id.as_str()));
    let v = get_json(&app, &format!("/Users/1/Items/{series_id}"), &token).await;
    assert_eq!(v["Type"], "Series");

    // ---- 季 ----
    let v = get_json(&app, &format!("/Shows/{series_id}/Seasons"), &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    let season_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    item_id_num(&season_id);
    assert_eq!(v["Items"][0]["IndexNumber"], 1);

    // season 统一支持：标记已看不应被 resolve_item_id 拒绝
    let v = post_json(
        &app,
        &format!("/Users/1/PlayedItems/{season_id}"),
        serde_json::json!({}),
        &token,
        StatusCode::OK,
    )
    .await;
    assert_eq!(v["Played"], true, "已看端点应回读 UserData.Played=true");

    // ---- 集（含剧集信息）：按集号收集，不依赖返回顺序 ----
    let v = get_json(
        &app,
        &format!("/Shows/{series_id}/Episodes?SeasonId={season_id}"),
        &token,
    )
    .await;
    assert_eq!(v["TotalRecordCount"], 2, "两集都应存在（集号提取不覆盖）");
    let mut ep_by_number = std::collections::BTreeMap::new();
    for item in v["Items"].as_array().unwrap() {
        let number = item["IndexNumber"].as_i64().expect("Episode 应有集号");
        let id = item["Id"].as_str().expect("Episode 应有 Id").to_string();
        item_id_num(&id);
        assert_eq!(item["SeriesName"], "Test Show", "集应携带剧集信息");
        assert_eq!(
            item["SeriesId"].as_str(),
            Some(series_id.as_str()),
            "集的 SeriesId 应指向所属剧集"
        );
        assert!(
            ep_by_number.insert(number, id).is_none(),
            "集号不应重复: {number}"
        );
    }
    assert_eq!(
        ep_by_number.keys().copied().collect::<Vec<_>>(),
        vec![1, 2],
        "应导入集号 1、2 各一集"
    );
    let ep1_id = ep_by_number.remove(&1).unwrap();
    let ep2_id = ep_by_number.remove(&2).unwrap();

    // ---- Episode 详情（带前缀直查）----
    let v = get_json(&app, &format!("/Users/1/Items/{ep1_id}"), &token).await;
    assert_eq!(v["Type"], "Episode");
    assert_eq!(v["SeriesId"].as_str(), Some(series_id.as_str()));

    // ---- Latest（最新入库）：按名字集合断言，不依赖同时间戳下的枚举顺序 ----
    let v = get_json(&app, "/Users/1/Items/Latest?Limit=10", &token).await;
    let mut names: Vec<&str> = v
        .as_array()
        .expect("Latest 应返回数组")
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["Big Buck Bunny", "Test Show"],
        "Latest 应返回入库的电影与剧集"
    );

    // ---- PlaybackInfo（Episode）----
    let v = get_json(&app, &format!("/Items/{ep1_id}/PlaybackInfo"), &token).await;
    let sources = v["MediaSources"].as_array().expect("MediaSources 应为数组");
    assert_eq!(sources.len(), 1, "单版本应只返回 1 个 MediaSource");
    let ms = &sources[0];
    assert!(
        ms["Id"].as_str().is_some_and(|s| !s.is_empty()),
        "MediaSource Id(uuid) 非空"
    );
    let direct_url = ms["DirectStreamUrl"].as_str().unwrap().to_string();
    let uuid = ms["Id"].as_str().unwrap().to_string();
    assert!(
        direct_url.starts_with("/s/"),
        "DirectStreamUrl 应为短票据 /s/{{ticket}}: {direct_url}"
    );
    // 对齐参考 Emby：MediaSource 顶层字段
    assert_eq!(ms["HasMixedProtocols"], false);
    assert_eq!(ms["AddApiKeyToDirectStreamUrl"], false);
    assert_eq!(ms["ReadAtNativeFramerate"], false);
    assert_eq!(ms["SupportsTranscoding"], false);
    assert_eq!(ms["SupportsDirectStream"], true);
    assert_eq!(ms["SupportsDirectPlay"], true);
    assert_eq!(ms["ItemId"].as_str(), Some(ep1_id.as_str()));
    assert!(ms["Chapters"].as_array().is_some());
    // 夹具全为不可达直链且已禁用 strm_probe_backfill：scan 不探测，无流信息。
    assert!(
        ms["MediaStreams"].as_array().is_some_and(|s| s.is_empty()),
        "禁用 strm 探测的直链夹具不应产生 MediaStreams"
    );
    assert!(v["PlaySessionId"].as_str().is_some_and(|s| !s.is_empty()));

    // ---- 票据匿名播放与认证 /Videos 直链（含小写别名）均 307 到直链 ----
    let redirect_cases = [
        (
            "票据播放",
            Request::get(direct_url.as_str())
                .body(Body::empty())
                .unwrap(),
        ),
        (
            "Videos 直链",
            user_get(&format!("/Videos/{uuid}/stream.mp4"), &token),
        ),
        (
            "小写 /videos 别名",
            user_get(&format!("/videos/{uuid}/stream.mp4"), &token),
        ),
    ];
    for (label, req) in redirect_cases {
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "{label}应返回 307"
        );
        assert_eq!(
            res.headers().get("location").unwrap(),
            "https://cdn.example.com/test-show-e1.mp4",
            "{label}应重定向到直链"
        );
    }

    // ---- 开播（play_count +1，Resume 依据）与进度上报（真实用户 token）----
    let playing = serde_json::json!({ "ItemId": ep1_id, "PlaySessionId": uuid });
    let _ = post_json(
        &app,
        "/Sessions/Playing",
        playing,
        &token,
        StatusCode::NO_CONTENT,
    )
    .await;

    let progress_ticks = 15_i64 * 60 * 10_000_000; // 15 分钟
    let progress = serde_json::json!({
        "ItemId": ep1_id,
        "PlaySessionId": uuid,
        "PositionTicks": progress_ticks,
        "IsPaused": false,
    });
    let _ = post_json(
        &app,
        "/Sessions/Playing/Progress",
        progress,
        &token,
        StatusCode::NO_CONTENT,
    )
    .await;

    // 详情回读用户进度（开播 +1、位置保留、未看完）
    let v = get_json(&app, &format!("/Users/1/Items/{ep1_id}"), &token).await;
    assert_eq!(
        v["UserData"]["PlaybackPositionTicks"], progress_ticks,
        "详情应回读播放位置"
    );
    assert_eq!(v["UserData"]["Played"], false, "15 分钟不应标记看完");
    assert_eq!(v["UserData"]["PlayCount"], 1, "开播上报应递增 play_count");

    // ---- 分页：Resume/NextUp 空页仍报分页前总数；季/剧下钻仅显式分页时切片 ----
    for path in [
        "/Users/1/Items/Resume?Limit=1&StartIndex=1",
        "/Shows/NextUp?Limit=1&StartIndex=1",
    ] {
        let v = get_json(&app, path, &token).await;
        assert!(
            v["Items"].as_array().unwrap().is_empty(),
            "{path} 越界页应无条目"
        );
        assert_eq!(v["TotalRecordCount"], 1, "{path} 空页仍应报分页前总数 1");
    }
    let v = get_json(
        &app,
        &format!("/Users/1/Items?ParentId={season_id}&Limit=1"),
        &token,
    )
    .await;
    assert_eq!(
        v["TotalRecordCount"], 2,
        "按季下钻 Limit=1 的总数应为分页前 2"
    );
    let page = v["Items"].as_array().unwrap();
    assert_eq!(page.len(), 1, "按季下钻 Limit=1 应精确返回 1 集");
    assert_eq!(
        page[0]["Id"].as_str(),
        Some(ep1_id.as_str()),
        "应按集号取 E01"
    );
    let v = get_json(
        &app,
        &format!("/Users/1/Items?ParentId={season_id}&Limit=1&StartIndex=1"),
        &token,
    )
    .await;
    assert_eq!(
        (
            v["TotalRecordCount"].as_i64(),
            v["Items"].as_array().unwrap().len()
        ),
        (Some(2), 1),
        "按季下钻第二页保留分页前总数 2"
    );
    assert_eq!(v["Items"][0]["Id"].as_str(), Some(ep2_id.as_str()));
    let v = get_json(
        &app,
        &format!("/Users/1/Items?ParentId={series_id}&Limit=1&StartIndex=1"),
        &token,
    )
    .await;
    assert_eq!(
        (
            v["TotalRecordCount"].as_i64(),
            v["Items"].as_array().unwrap().len()
        ),
        (Some(1), 0),
        "按剧下钻越界页保留季总数 1"
    );

    // ---- Resume（续看）：同剧只出 anchor 一集；E01 看了一半 → 代表集即 E01 ----
    let v = get_json(&app, "/Users/1/Items/Resume", &token).await;
    assert_eq!(v["TotalRecordCount"], 1, "续看应只含看了一半的 E01");
    let resume = v["Items"].as_array().unwrap();
    assert_eq!(resume.len(), 1);
    assert_eq!(resume[0]["Id"].as_str(), Some(ep1_id.as_str()));
    assert_eq!(resume[0]["Type"], "Episode");
    assert_eq!(
        resume[0]["UserData"]["PlaybackPositionTicks"], progress_ticks,
        "续看位置应保留"
    );
    assert_eq!(resume[0]["UserData"]["Played"], false);

    // ---- NextUp：E01 未看完 → 每剧一条代表集即 E01 ----
    let v = get_json(&app, "/Shows/NextUp", &token).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "未看完的 E01 应是该剧唯一 NextUp 代表集"
    );
    assert_eq!(
        v["Items"][0]["Id"].as_str(),
        Some(ep1_id.as_str()),
        "未看完的 E01 应出现在 NextUp"
    );

    // ---- NextUp 按 SeriesId 下钻：当前季从 anchor 起的全部未看完集 ----
    let v = get_json(&app, &format!("/Shows/NextUp?SeriesId={series_id}"), &token).await;
    let ids: Vec<String> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        vec![ep1_id.clone(), ep2_id.clone()],
        "SeriesId 过滤应返回该系列全部未看完集，并按集序升序（E01、E02）"
    );
    // 合法 i- 前缀但不存在 → 空；裸数字按现行协议视为非法并忽略过滤（退化全量）。
    let v = get_json(&app, "/Shows/NextUp?SeriesId=i-99999", &token).await;
    assert_eq!(
        v["TotalRecordCount"], 0,
        "不存在的 i- 系列不应出现在 NextUp"
    );
    let bare_series = series_id.strip_prefix("i-").unwrap();
    let v = get_json(
        &app,
        &format!("/Shows/NextUp?SeriesId={bare_series}"),
        &token,
    )
    .await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "裸数字 SeriesId 按现行协议被忽略过滤，退化为全量 NextUp"
    );

    // ---- 停止播放（E01 看完：位置 ≥ 总时长 80%）----
    let stopped = serde_json::json!({
        "ItemId": ep1_id,
        "PositionTicks": 30_i64 * 60 * 10_000_000,
        "RunTimeTicks": 30_i64 * 60 * 10_000_000,
        "PlayedToCompletion": true,
    });
    let _ = post_json(
        &app,
        "/Sessions/Playing/Stopped",
        stopped,
        &token,
        StatusCode::NO_CONTENT,
    )
    .await;

    // E01 看完 → 同剧代表集顺延第一个未看集 E02（现行 Resume 语义，不保留已完成集）。
    let v = get_json(&app, "/Users/1/Items/Resume", &token).await;
    assert_eq!(v["TotalRecordCount"], 1, "看完 E01 后同剧代表集顺延到 E02");
    let resume = v["Items"].as_array().unwrap();
    assert_eq!(
        resume[0]["Id"].as_str(),
        Some(ep2_id.as_str()),
        "看完的 anchor 顺延到下一未看集 E02，不返回已完成集本身"
    );
    assert_eq!(resume[0]["Type"], "Episode");
    assert_eq!(
        resume[0]["UserData"]["PlaybackPositionTicks"], 0,
        "未开播的 E02 从头续看，位置为 0"
    );

    // NextUp 同步推进到 E02（全量与 SeriesId 下钻一致）
    let v = get_json(&app, "/Shows/NextUp", &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    assert_eq!(
        v["Items"][0]["Id"].as_str(),
        Some(ep2_id.as_str()),
        "NextUp 应推进到 E02"
    );
    let v = get_json(&app, &format!("/Shows/NextUp?SeriesId={series_id}"), &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    assert_eq!(v["Items"][0]["Id"].as_str(), Some(ep2_id.as_str()));

    // ---- 收藏：写操作响应回读 + 详情回读 + 收藏过滤列表 ----
    let v = post_json(
        &app,
        &format!("/Users/1/FavoriteItems/{movie_id}"),
        serde_json::json!({}),
        &token,
        StatusCode::OK,
    )
    .await;
    assert_eq!(v["IsFavorite"], true, "收藏端点应回读 IsFavorite=true");
    assert_eq!(v["Played"], false, "未开播的电影不应被标记已看");

    let v = get_json(&app, &format!("/Users/1/Items/{movie_id}"), &token).await;
    assert_eq!(v["UserData"]["IsFavorite"], true, "收藏应生效");

    // 收藏列表查询：Filters=IsFavorite 应返回该收藏项（防 list_favorites 绑参错位回归）
    let v = get_json(&app, "/Users/1/Items?Filters=IsFavorite", &token).await;
    assert_eq!(v["TotalRecordCount"], 1, "收藏列表 total 应为 1");
    assert_eq!(
        v["Items"].as_array().unwrap().len(),
        1,
        "收藏列表应只含 1 项"
    );
    assert_eq!(
        v["Items"][0]["Id"].as_str(),
        Some(movie_id.as_str()),
        "收藏列表应包含已收藏的电影"
    );

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// Movie 粒度进度：真实用户登录上报开播/进度 → 详情与 Resume 回读 Movie 及位置。
///
/// 验收路径为 `/Users/1/Items`、`/Users/1/Items/{id}`、`/Users/1/Items/Resume`。
#[tokio::test]
async fn movie_progress_resume() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();

    let app = router(state.clone());
    let token = login_token(&app).await;

    // 找 Movie id（列表走 /Users/{uid}/Items，ID 带 i- 前缀）
    let v = get_json(&app, "/Users/1/Items?IncludeItemTypes=Movie", &token).await;
    assert_eq!(v["TotalRecordCount"], 1);
    let movie_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    item_id_num(&movie_id);
    assert_eq!(v["Items"][0]["Type"], "Movie");

    // 开播（play_count +1，Resume 依据）→ 上报进度
    let _ = post_json(
        &app,
        "/Sessions/Playing",
        serde_json::json!({ "ItemId": movie_id }),
        &token,
        StatusCode::NO_CONTENT,
    )
    .await;
    let progress_ticks = 5_i64 * 60 * 10_000_000; // 5 分钟
    let _ = post_json(
        &app,
        "/Sessions/Playing/Progress",
        serde_json::json!({
            "ItemId": movie_id,
            "PositionTicks": progress_ticks,
        }),
        &token,
        StatusCode::NO_CONTENT,
    )
    .await;

    // 详情回读用户进度
    let v = get_json(&app, &format!("/Users/1/Items/{movie_id}"), &token).await;
    assert_eq!(v["Type"], "Movie");
    assert_eq!(
        v["UserData"]["PlaybackPositionTicks"], progress_ticks,
        "详情应回读电影播放位置"
    );
    assert_eq!(v["UserData"]["Played"], false);
    assert_eq!(v["UserData"]["PlayCount"], 1);

    // Resume（Movie 粒度）：看到一半的电影出现在续看，位置保留
    let v = get_json(&app, "/Users/1/Items/Resume", &token).await;
    assert_eq!(v["TotalRecordCount"], 1, "电影看到一半应进入 Resume");
    let items = v["Items"].as_array().unwrap();
    assert_eq!(items[0]["Id"].as_str(), Some(movie_id.as_str()));
    assert_eq!(items[0]["Type"], "Movie");
    assert_eq!(
        items[0]["UserData"]["PlaybackPositionTicks"], progress_ticks,
        "续看位置应保留"
    );

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// 非法 ItemId：详情走现行 `/Users/{uid}/Items/{id}` 协议——合法前缀且存在才 200；
/// 裸数字（含存在条目的裸 ID）、未知前缀、错误命名空间、合法前缀但不存在 → 404。
/// PlaybackInfo 同样要求 `i-{id}` 且媒体源存在（不存在/非法 → 404）。
#[tokio::test]
async fn invalid_item_ids() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    let app = router(state.clone());
    let token = login_token(&app).await;

    // 先验证有效 i- ID 可 200：证明下面的 404 不是路由缺失或认证失败。
    let v = get_json(&app, "/Users/1/Items?IncludeItemTypes=Movie", &token).await;
    let movie_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    let bare_movie = item_id_num(&movie_id).to_string();
    let _ = get_json(&app, &format!("/Users/1/Items/{movie_id}"), &token).await;
    let _ = get_json(
        &app,
        &format!("/Users/1/Items/{movie_id}/PlaybackInfo"),
        &token,
    )
    .await;

    // 详情：裸数字（含真实存在的条目裸 ID）不再兼容；未知/错误前缀与不存在 i- ID 均 404。
    let invalid_detail_paths = [
        format!("/Users/1/Items/{bare_movie}"),
        "/Users/1/Items/99999".to_string(),
        "/Users/1/Items/x-1".to_string(),
        "/Users/1/Items/i-abc".to_string(),
        "/Users/1/Items/i-0".to_string(),
        "/Users/1/Items/i-99999".to_string(),
        "/Users/1/Items/i-99998".to_string(),
        "/Users/1/Items/i-99997".to_string(),
        "/Users/1/Items/l-1".to_string(),
        "/Users/1/Items/g-1".to_string(),
        "/Users/1/Items/s-1".to_string(),
        "/Users/1/Items/p-999999".to_string(),
    ];
    for path in &invalid_detail_paths {
        let res = app.clone().oneshot(user_get(path, &token)).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "GET {path} 应 404");
    }

    // PlaybackInfo：旧 `/Items/{id}` 路由已移除；现行 `/Items/{id}/PlaybackInfo` 与带 userId 别名
    // 对裸数字/非法前缀/不存在的 i- ID 均应 404。
    let invalid_playback_paths = [
        "/Items/99999/PlaybackInfo".to_string(),
        "/Items/x-1/PlaybackInfo".to_string(),
        "/Items/i-99999/PlaybackInfo".to_string(),
        format!("/Items/{bare_movie}/PlaybackInfo"),
        format!("/Users/1/Items/{bare_movie}/PlaybackInfo"),
        "/Users/1/Items/i-99999/PlaybackInfo".to_string(),
    ];
    for path in &invalid_playback_paths {
        let res = app.clone().oneshot(user_get(path, &token)).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "GET {path} 应 404");
    }

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}
/// 多版本详情与 PlaybackInfo：真实 STRM 扫描重扫后，在 SQLite 夹具补种同一影片的本地第二版本。
///
/// 两接口须按稳定顺序返回全部来源（首源 `Default`、其余 `Grouping`），单源与不存在条目的
/// 语义保持兼容，每个来源的 `DirectStreamUrl` 应可独立取流；远端 STRM 仅断言重定向，不发外网请求。
#[tokio::test]
async fn detail_and_playback_info_share_movie_versions() {
    let state = test_state().await;
    let lib = sample_library();
    let importer = Importer::new(state.db.clone());
    importer.scan(&lib).await.unwrap();
    let app = router(state.clone());
    let token = login_token(&app).await;

    // 单源真实 STRM 入库并重扫：详情与 PlaybackInfo 仍应返回同一唯一来源，重扫不换 uuid。
    let movies = get_json(&app, "/Users/1/Items?IncludeItemTypes=Movie", &token).await;
    assert_eq!(movies["TotalRecordCount"], 1, "样片库应导入 1 部独立电影");
    assert_eq!(movies["Items"][0]["Name"], "Big Buck Bunny");
    let item_id = movies["Items"][0]["Id"].as_str().unwrap().to_string();
    let numeric_id = item_id_num(&item_id);
    let before = get_json(&app, &format!("/Items/{item_id}/PlaybackInfo"), &token).await;
    let first_uuid = before["MediaSources"][0]["Id"]
        .as_str()
        .unwrap()
        .to_string();
    let first_name = before["MediaSources"][0]["Name"]
        .as_str()
        .unwrap()
        .to_string();
    importer.scan(&lib).await.unwrap();
    let single_detail = get_json(&app, &format!("/Users/1/Items/{item_id}"), &token).await;
    let single_playback = get_json(&app, &format!("/Items/{item_id}/PlaybackInfo"), &token).await;
    for (label, sources) in [
        ("详情", &single_detail["MediaSources"]),
        ("PlaybackInfo", &single_playback["MediaSources"]),
    ] {
        let sources = sources.as_array().unwrap();
        assert_eq!(sources.len(), 1, "重扫后单源{label}应仍只有 1 个来源");
        assert_eq!(
            sources[0]["Id"].as_str(),
            Some(first_uuid.as_str()),
            "重扫后{label}应保留首源 uuid"
        );
        assert_eq!(sources[0]["Type"], "Default", "单源应保持 Default");
    }
    assert_eq!(
        single_playback["PlaySessionId"].as_str(),
        Some(first_uuid.as_str())
    );

    // 夹具构造“已存在多源数据库”：同一影片追加真实本地 10 字节文件的第二来源。
    let local_dir = emrs_infra::test_support::temp_dir("items-versions");
    let local_file = local_dir.join("big-buck-bunny-1080p.mp4");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(&local_file, b"0123456789").unwrap();
    let local_path = local_file.to_string_lossy().replace('\\', "/");
    let second_uuid = "00000000-0000-4000-8000-000000000017";
    let second_name = "Big Buck Bunny (2008) 1080p.mp4";
    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, status, protocol, path, container, \
         file_size, file_duration, metadata, chapters, created_at, updated_at) \
         VALUES (?, ?, ?, 'ok', 'file', ?, 'mp4', 10, 10, '[]', '[]', ?, ?)",
    )
    .bind(second_uuid)
    .bind(numeric_id as i64)
    .bind(second_name)
    .bind(&local_path)
    .bind("2026-01-01T00:00:00.0000000Z")
    .bind("2026-01-01T00:00:00.0000000Z")
    .execute(state.db.pool())
    .await
    .unwrap();

    let playback = get_json(&app, &format!("/Items/{item_id}/PlaybackInfo"), &token).await;
    let playback_sources = playback["MediaSources"]
        .as_array()
        .expect("PlaybackInfo 应返回 MediaSources 数组");
    assert_eq!(
        playback_sources.len(),
        2,
        "PlaybackInfo 应返回同一影片的两个来源"
    );
    let detail = get_json(&app, &format!("/Users/1/Items/{item_id}"), &token).await;
    let detail_sources = detail["MediaSources"]
        .as_array()
        .expect("多源详情应返回 MediaSources 数组");
    assert_eq!(
        detail_sources.len(),
        2,
        "详情应与 PlaybackInfo 对齐返回两个来源"
    );

    for (label, sources) in [("PlaybackInfo", playback_sources), ("详情", detail_sources)] {
        let ids: Vec<&str> = sources.iter().map(|s| s["Id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            vec![first_uuid.as_str(), second_uuid],
            "{label} 应按稳定的来源顺序返回全部版本"
        );
        let types: Vec<&str> = sources
            .iter()
            .map(|s| s["Type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            vec!["Default", "Grouping"],
            "{label} 全列表首源 Default，其余 Grouping"
        );
        assert_eq!(
            sources[0]["Name"].as_str(),
            Some(first_name.as_str()),
            "{label} 首源应为原 STRM 来源"
        );
        assert_eq!(
            sources[1]["Name"].as_str(),
            Some(second_name),
            "{label} 第二源应为补种的本地版本"
        );
        assert_eq!(
            sources[1]["Path"].as_str(),
            Some(local_path.as_str()),
            "{label} 第二源应指向真实本地文件"
        );
        for source in sources {
            assert_eq!(
                source["ItemId"].as_str(),
                Some(item_id.as_str()),
                "{label} 每个来源的 ItemId 应指向同一影片"
            );
            assert!(
                source["DirectStreamUrl"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("/s/")),
                "{label} 每个来源都应带短票据 DirectStreamUrl"
            );
        }
    }
    assert_eq!(
        playback["PlaySessionId"].as_str(),
        Some(first_uuid.as_str()),
        "多源 PlaySessionId 仍取首源 uuid"
    );

    // 除各自短票据外，详情与 PlaybackInfo 的媒体源结构应完全一致。
    let stable = |sources: &[Value]| -> Vec<Value> {
        sources
            .iter()
            .map(|source| {
                let mut source = source.clone();
                source.as_object_mut().unwrap().remove("DirectStreamUrl");
                source
            })
            .collect()
    };
    assert_eq!(
        stable(detail_sources),
        stable(playback_sources),
        "详情与 PlaybackInfo 应返回同一组媒体源"
    );

    // 每个来源的票据都应独立可用：STRM 首源 307 到直链（不跟随、不联网），本地第二源 200 返回真实字节。
    for sources in [playback_sources, detail_sources] {
        for source in sources {
            let ticket_url = source["DirectStreamUrl"].as_str().unwrap();
            let res = app
                .clone()
                .oneshot(Request::get(ticket_url).body(Body::empty()).unwrap())
                .await
                .unwrap();
            if source["Id"].as_str() == Some(first_uuid.as_str()) {
                assert_eq!(
                    res.status(),
                    StatusCode::TEMPORARY_REDIRECT,
                    "STRM 首源票据应 307"
                );
                assert_eq!(
                    res.headers().get("location").unwrap(),
                    "https://cdn.example.com/bbb-2008.mp4"
                );
            } else {
                assert_eq!(source["Id"].as_str(), Some(second_uuid));
                assert_eq!(res.status(), StatusCode::OK, "本地第二源票据应 200 直出");
                let body = res.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(body.to_vec(), b"0123456789", "本地第二源应返回真实 10 字节");
            }
        }
    }

    // 错误语义：没有媒体源的 item 上 PlaybackInfo 仍应 404。
    let missing = numeric_id + 100_000;
    let res = app
        .clone()
        .oneshot(user_get(
            &format!("/Items/i-{missing}/PlaybackInfo"),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "无来源 PlaybackInfo 应保持 404"
    );

    let _ = std::fs::remove_dir_all(&local_dir);
    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// People 兼容：`/Users/{uid}/Items/p-{id}` 详情 + `PersonIds` 列表过滤。
/// 验证 Hills 等客户端 person 主页的两个关键请求：详情非 404、列表按人过滤。
#[tokio::test]
async fn person_detail_and_filter() {
    let state = test_state().await;
    let lib = sample_library();
    let importer = Importer::new(state.db.clone());
    importer.scan(&lib).await.unwrap();

    // 找电影 id（列表走 /Users/{uid}/Items 活动路由）
    let app = router(state.clone());
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Items?IncludeItemTypes=Movie"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["TotalRecordCount"], 1);
    let movie_id: i64 = emrs_core::emby::parse_id(v["Items"][0]["Id"].as_str().unwrap())
        .map(|(_, id)| id)
        .unwrap();

    // 造一条 people + item_people（模拟刮削写入的演职员关联）
    let now = "2026-08-22T00:00:00.0000000Z";
    sqlx::query(
        "INSERT INTO people (tmdb_id, name, gender, created_at, updated_at) \
         VALUES ('10001', 'Test Actor', 2, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(state.db.pool())
    .await
    .unwrap();
    let person_id: i64 = sqlx::query_scalar("SELECT id FROM people WHERE tmdb_id = '10001'")
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO item_people (item_id, people_id, role, character_name, sort_order) \
         VALUES (?, ?, 'Actor', 'Bunny', 0)",
    )
    .bind(movie_id)
    .bind(person_id)
    .execute(state.db.pool())
    .await
    .unwrap();

    let person_path = format!("/Users/1/Items/p-{person_id}");

    // 1) Person 详情：p-{id} 应返回 Person DTO（此前 404）
    let res = app.clone().oneshot(auth_get(&person_path)).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "person 详情应 200: {person_path}"
    );
    let v = json_body(res).await;
    assert_eq!(v["Type"], "Person");
    assert_eq!(v["Name"], "Test Actor");
    assert_eq!(
        v["Id"].as_str().unwrap(),
        person_path.rsplit('/').next().unwrap()
    );
    assert!(v["ProviderIds"].is_object(), "ProviderIds 应存在");

    // 2) PersonIds 过滤：返回该人的电影
    let res = app
        .clone()
        .oneshot(auth_get(&format!(
            "/Users/1/Items?PersonIds=p-{person_id}&IncludeItemTypes=Movie"
        )))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["TotalRecordCount"], 1, "按 person 过滤应命中已关联的电影");
    assert_eq!(
        v["Items"][0]["Id"].as_str().unwrap(),
        format!("i-{movie_id}")
    );

    // 3) PersonIds 过滤：该人未关联 Series → 空
    let res = app
        .clone()
        .oneshot(auth_get(&format!(
            "/Users/1/Items?PersonIds=p-{person_id}&IncludeItemTypes=Series"
        )))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(v["TotalRecordCount"], 0, "未关联 Series 应返回空");

    // 4) 不存在的 person → 404
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Items/p-999999"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "不存在 person 应 404");

    // 5) 非法 p- 后缀 → 404
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Items/p-abc"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "非法 p- 后缀应 404");

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// 回归：ParentId 按类型前缀判型（修复 library.id 与 item.id 裸数字撞车）。
/// l-{libId} → 该库电影列表；i-{seriesId} → 季列表；i-{seasonId} → 集列表。
#[tokio::test]
async fn parent_id_prefix_dispatch() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    let app = router(state.clone());

    // /Users/{uid}/Views → 库 Id 带 l- 前缀
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Views"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    let lib_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    assert!(lib_id.starts_with("l-"), "库 Id 应带 l- 前缀: {lib_id}");

    // 原 bug 用例：ParentId=l-{libId}&IncludeItemTypes=Movie → 该库电影
    let res = app
        .clone()
        .oneshot(auth_get(&format!(
            "/Users/1/Items?ParentId={lib_id}&IncludeItemTypes=Movie"
        )))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "ParentId=l-{{libId}} 应命中该库 1 部电影"
    );
    let movie_id = v["Items"][0]["Id"].as_str().unwrap();
    assert!(
        movie_id.starts_with("i-"),
        "movie Id 应带 i- 前缀: {movie_id}"
    );

    // ParentId=i-{seriesId} → 季列表
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Items?IncludeItemTypes=Series"))
        .await
        .unwrap();
    let v = json_body(res).await;
    let series_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    assert!(
        series_id.starts_with("i-"),
        "series Id 应带 i- 前缀: {series_id}"
    );

    let res = app
        .clone()
        .oneshot(auth_get(&format!("/Users/1/Items?ParentId={series_id}")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "ParentId=i-{{seriesId}} 应返回 1 个季"
    );
    let season_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    assert!(season_id.starts_with("i-"));

    // ParentId=i-{seasonId} → 集列表（2 集）
    let res = app
        .clone()
        .oneshot(auth_get(&format!("/Users/1/Items?ParentId={season_id}")))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 2,
        "ParentId=i-{{seasonId}} 应返回 2 集"
    );

    // 裸数字不再兼容：ParentId={seriesId 数字} 视为非法父级，返回空
    let bare_series = series_id.strip_prefix("i-").unwrap();
    let res = app
        .clone()
        .oneshot(auth_get(&format!("/Users/1/Items?ParentId={bare_series}")))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 0,
        "裸数字 ParentId 不再兼容，应返回空"
    );

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// 回归：带 `SearchTerm` 时 `/Users/{uid}/Items` 必须按关键词过滤，
/// 即使 `IncludeItemTypes` 含 `Series`（此前纯 Series 分支静默丢弃搜索，返回全部）。
/// 复现 Hills 客户端 `SearchTerm=xue` / `SearchTerm=血.` + `IncludeItemTypes=Movie,Series` 返回整表。
#[tokio::test]
async fn items_search_term_filters_with_series_types() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    let app = router(state.clone());

    // 1) 带 SearchTerm + IncludeItemTypes=Movie,Series：只返回标题命中的条目，不能退回整表
    let res = app
        .clone()
        .oneshot(auth_get(
            "/Users/1/Items?IncludeItemTypes=Movie,Series&SearchTerm=Bunny",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"],
        1,
        "SearchTerm=Bunny 应命中 1 部（Big Buck Bunny），实际 {count}",
        count = v["TotalRecordCount"]
    );
    assert_eq!(v["Items"][0]["Name"], "Big Buck Bunny");

    // 2) 命中 Series 一侧（case 不敏感）
    let res = app
        .clone()
        .oneshot(auth_get(
            "/Users/1/Items?IncludeItemTypes=Movie,Series&SearchTerm=show",
        ))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "SearchTerm=show 应命中 'Test Show'（大小写不敏感）"
    );
    assert_eq!(v["Items"][0]["Name"], "Test Show");

    // 3) 无匹配关键词 → 空（证明确实被过滤，而非整表返回）
    let res = app
        .clone()
        .oneshot(auth_get(
            "/Users/1/Items?IncludeItemTypes=Movie,Series&SearchTerm=zzz_no_match",
        ))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 0,
        "无匹配 SearchTerm 应返回 0 条，不能回退为整表"
    );

    // 4) 客户端单字搜索会在词尾附带 '.'（如 Hills `SearchTerm=我.`）：须剥掉尾部 '.' 再匹配，
    //    否则 LIKE `%我.%` 里的 `.` 被当字面量，命中 0 条
    let res = app
        .clone()
        .oneshot(auth_get(
            "/Users/1/Items?IncludeItemTypes=Movie,Series&SearchTerm=Bunny.",
        ))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "尾部 '.' 应被剥掉：SearchTerm=Bunny. 仍命中 Big Buck Bunny"
    );
    assert_eq!(v["Items"][0]["Name"], "Big Buck Bunny");

    // 5) 无 SearchTerm 的纯 Series 分支仍按旧路径返回全部剧
    let res = app
        .clone()
        .oneshot(auth_get("/Users/1/Items?IncludeItemTypes=Series"))
        .await
        .unwrap();
    let v = json_body(res).await;
    assert_eq!(
        v["TotalRecordCount"], 1,
        "纯 Series 无搜索仍应走原分支返回该剧"
    );
    assert_eq!(v["Items"][0]["Name"], "Test Show");

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// 构建单电影库：库名取自最后一级目录名，电影名取自 strm 文件名（剥离年份）。
fn make_single_movie_lib(lib_name: &str, movie_name: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = emrs_infra::test_support::temp_dir(&format!("items-latest-{lib_name}-{n}"));
    let dir = root.join(lib_name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{movie_name} (2008).strm")),
        format!("# 直链\nhttps://cdn.example.com/{movie_name}.mp4\n"),
    )
    .unwrap();
    dir
}

/// 取 Latest 端点返回的 Name 列表（None=不传 ParentId，跨库全量）。
async fn latest_names(app: &axum::Router, parent: Option<&str>) -> Vec<String> {
    let path = match parent {
        Some(p) => format!("/Users/1/Items/Latest?ParentId={p}"),
        None => "/Users/1/Items/Latest?Limit=10".to_string(),
    };
    let v = json_body(app.clone().oneshot(auth_get(&path)).await.unwrap()).await;
    v.as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
}

/// 回归：`/Users/{uid}/Items/Latest?ParentId=l-{libId}` 按媒体库过滤。
/// 此前 `users_latest` 完全忽略 ParentId，返回全库最新条目。
#[tokio::test]
async fn latest_parent_id_filter() {
    let state = test_state().await;
    // 两个独立库，各一部电影，名字不同以便按归属断言
    let lib_a = make_single_movie_lib("LibAlpha", "Alpha Movie");
    let lib_b = make_single_movie_lib("LibBeta", "Beta Movie");
    let importer = Importer::new(state.db.clone());
    importer.scan(&lib_a).await.unwrap();
    importer.scan(&lib_b).await.unwrap();
    let app = router(state.clone());

    // /Users/{uid}/Views → 按 Name 取两库 Id
    let v = json_body(
        app.clone()
            .oneshot(auth_get("/Users/1/Views"))
            .await
            .unwrap(),
    )
    .await;
    let id_by_name: std::collections::HashMap<String, String> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| {
            (
                it["Name"].as_str().unwrap().to_string(),
                it["Id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let alpha_id = id_by_name.get("LibAlpha").unwrap();
    let beta_id = id_by_name.get("LibBeta").unwrap();

    // 无 ParentId → 全库最新，应同时含 Alpha 与 Beta
    let names = latest_names(&app, None).await;
    assert!(
        names.contains(&"Alpha Movie".to_string()) && names.contains(&"Beta Movie".to_string()),
        "无 ParentId 应跨库返回: {names:?}"
    );

    // ParentId=l-{alpha} → 仅 Alpha 库
    let names = latest_names(&app, Some(alpha_id)).await;
    assert!(
        names.contains(&"Alpha Movie".to_string()) && !names.contains(&"Beta Movie".to_string()),
        "ParentId=alpha 应仅含 Alpha 库: {names:?}"
    );

    // ParentId=l-{beta} → 仅 Beta 库
    let names = latest_names(&app, Some(beta_id)).await;
    assert!(
        names.contains(&"Beta Movie".to_string()) && !names.contains(&"Alpha Movie".to_string()),
        "ParentId=beta 应仅含 Beta 库: {names:?}"
    );

    // 非法父级（裸数字）→ 空
    let v = json_body(
        app.clone()
            .oneshot(auth_get("/Users/1/Items/Latest?ParentId=999"))
            .await
            .unwrap(),
    )
    .await;
    assert!(v.as_array().unwrap().is_empty(), "裸数字 ParentId 应返回空");

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib_a).parent().unwrap());
    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib_b).parent().unwrap());
}
/// 统一列表查询夹具的库/条目/分类 ID。
struct Fx {
    lib_a: i64,
    lib_b: i64,
    movie: i64,
    tie1: i64,
    tie2: i64,
    other: i64,
    series: i64,
    episode: i64,
    ga: i64,
    gd: i64,
    studio: i64,
    actor: i64,
}

const FAV_SQL: &str =
    "INSERT INTO user_item_data (user_id, item_id, played, is_favorite) VALUES (1, ?, ?, 1)";

/// 查询单值 i64（夹具专用）。
async fn one(db: &emrs_infra::db::Db, sql: &str) -> i64 {
    let q = sqlx::query_scalar::<_, i64>(sql);
    q.fetch_one(db.pool()).await.unwrap()
}

/// 按顺序绑定 i64 参数并执行夹具 SQL。
async fn ex(db: &emrs_infra::db::Db, sql: &str, vals: &[i64]) {
    let mut q = sqlx::query(sql);
    for v in vals {
        q = q.bind(*v);
    }
    q.execute(db.pool()).await.unwrap();
}

/// 插入最小 item 行（其余列走默认值）并返回其 ID。
async fn add_item(db: &emrs_infra::db::Db, ty: &str, lib: i64, title: &str) -> i64 {
    let q = sqlx::query_scalar(
        "INSERT INTO item (type, library_id, title) VALUES (?, ?, ?) RETURNING id",
    );
    let q = q.bind(ty).bind(lib).bind(title);
    q.fetch_one(db.pool()).await.unwrap()
}

/// 写入 item 关联表（只绑定两列，其余默认值）。
async fn link(db: &emrs_infra::db::Db, tbl: &str, col: &str, item: i64, rel: i64) {
    let sql = format!("INSERT INTO {tbl} (item_id, {col}) VALUES (?, ?)");
    ex(db, &sql, &[item, rel]).await;
}

/// 在真实扫描的 `sample_library` 上补第二库、同标题电影、分类关联与收藏进度；
/// 单集 E01 的媒体时长置为 1430 秒，用于断言分页补全媒体源。
async fn seed(state: &AppState) -> Fx {
    let db = &state.db;
    let q = "SELECT id FROM item WHERE type='movie' AND title='Big Buck Bunny'";
    let movie = one(db, q).await;
    let q = "SELECT id FROM item WHERE type='series' AND title='Test Show'";
    let series = one(db, q).await;
    let q = "SELECT id FROM item WHERE type='episode' AND episode_number=1";
    let episode = one(db, q).await;
    let q = "SELECT library_id FROM item WHERE title='Big Buck Bunny'";
    let lib_a = one(db, q).await;
    let q = "INSERT INTO library (name) VALUES ('Catalog Second')";
    ex(db, q, &[]).await;
    let lib_b = one(db, "SELECT id FROM library WHERE name='Catalog Second'").await;
    let tie1 = add_item(db, "movie", lib_a, "Tie Movie").await;
    let tie2 = add_item(db, "movie", lib_a, "Tie Movie").await;
    let other = add_item(db, "movie", lib_b, "Other Movie").await;
    let q = "UPDATE media_source SET file_duration=1430 WHERE item_id=?";
    ex(db, q, &[episode]).await;
    for q in [
        "INSERT INTO genre (name) VALUES ('Action')",
        "INSERT INTO genre (name) VALUES ('Drama')",
        "INSERT INTO studio (name) VALUES ('Studio One')",
        "INSERT INTO tag (name) VALUES ('tagA')",
        "INSERT INTO tag (name) VALUES ('tagB')",
        "INSERT INTO people (tmdb_id, name) VALUES ('99001', 'Catalog Actor')",
    ] {
        ex(db, q, &[]).await;
    }
    let ga = one(db, "SELECT id FROM genre WHERE name='Action'").await;
    let gd = one(db, "SELECT id FROM genre WHERE name='Drama'").await;
    let studio = one(db, "SELECT id FROM studio WHERE name='Studio One'").await;
    let tag_a = one(db, "SELECT id FROM tag WHERE name='tagA'").await;
    let tag_b = one(db, "SELECT id FROM tag WHERE name='tagB'").await;
    let actor = one(db, "SELECT id FROM people WHERE tmdb_id='99001'").await;

    // movie：Action、Studio One、Actor、tagA+tagB、收藏已看；series：Action、Actor、tagA、收藏未看。
    // other：Drama、tagB、收藏已看；episode：收藏未看。
    for item in [movie, series] {
        link(db, "item_genre", "genre_id", item, ga).await;
        link(db, "item_people", "people_id", item, actor).await;
        link(db, "item_tag", "tag_id", item, tag_a).await;
    }
    link(db, "item_genre", "genre_id", other, gd).await;
    link(db, "item_studio", "studio_id", movie, studio).await;
    link(db, "item_tag", "tag_id", movie, tag_b).await;
    link(db, "item_tag", "tag_id", other, tag_b).await;
    for (item, played) in [(movie, 1), (series, 0), (other, 1), (episode, 0)] {
        ex(db, FAV_SQL, &[item, played]).await;
    }
    Fx {
        lib_a,
        lib_b,
        movie,
        tie1,
        tie2,
        other,
        series,
        episode,
        ga,
        gd,
        studio,
        actor,
    }
}

/// GET `/Users/1/Items?...` 并解析 JSON。
async fn items(app: &axum::Router, token: &str, q: &str) -> Value {
    get_json(app, &format!("/Users/1/Items?{q}"), token).await
}

/// 提取 ItemsResponse 的 ItemId 顺序列表。
fn ids(v: &Value) -> Vec<String> {
    let rows = v["Items"].as_array().unwrap();
    rows.iter()
        .map(|i| i["Id"].as_str().unwrap().to_string())
        .collect()
}

/// 读取 TotalRecordCount。
fn total(v: &Value) -> i64 {
    v["TotalRecordCount"].as_i64().unwrap()
}

/// 断言 Items 的 ID 顺序与总数。
fn check(v: &Value, want: &[&String], n: i64) {
    let want: Vec<String> = want.iter().map(|s| (*s).clone()).collect();
    assert_eq!((ids(v), total(v)), (want, n));
}

/// 取 Items 中指定 ItemId 的条目。
fn by_id<'a>(v: &'a Value, id: &str) -> &'a Value {
    let rows = v["Items"].as_array().unwrap();
    rows.iter().find(|i| i["Id"] == id).unwrap()
}

/// 第 3 阶段统一列表查询：分页总数、空页、稳定跨页、混合类型与按库过滤。
#[tokio::test]
async fn items_query_paginates_mixed_types_with_stable_order() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    let f = seed(&state).await;
    let app = router(state.clone());
    let token = login_token(&app).await;
    let (m, t1, t2, o, s) = (
        format!("i-{}", f.movie),
        format!("i-{}", f.tie1),
        format!("i-{}", f.tie2),
        format!("i-{}", f.other),
        format!("i-{}", f.series),
    );

    // Movie 分页：每页真实总数、按标题+i.id 跨页不重不漏、重复页、末页/越界空页。
    let mut got = Vec::new();
    for start in 0..4 {
        let q = format!("IncludeItemTypes=Movie&Limit=1&StartIndex={start}");
        let v = items(&app, &token, &q).await;
        assert_eq!(total(&v), 4, "{q}");
        got.extend(ids(&v));
    }
    assert_eq!(got, vec![m.clone(), o.clone(), t1.clone(), t2.clone()]);
    let v = items(&app, &token, "IncludeItemTypes=Movie&Limit=1&StartIndex=2").await;
    check(&v, &[&t1], 4);
    for start in [4, 99] {
        let q = format!("IncludeItemTypes=Movie&Limit=1&StartIndex={start}");
        let v = items(&app, &token, &q).await;
        assert_eq!((ids(&v).len(), total(&v)), (0, 4), "{q}");
    }
    // Limit 非负归一化：0/负值空行但保留总数；负 StartIndex 按 0。
    for q in [
        "IncludeItemTypes=Movie&Limit=0",
        "IncludeItemTypes=Movie&Limit=-5",
    ] {
        let v = items(&app, &token, q).await;
        assert_eq!((ids(&v).len(), total(&v)), (0, 4), "{q}");
    }
    let v = items(&app, &token, "IncludeItemTypes=Movie&Limit=1&StartIndex=-7").await;
    check(&v, &[&m], 4);

    // 混合 Movie,Series,Video：两类型并去重，跨页保留总数。
    let mut mixed = Vec::new();
    for start in [0, 2, 4] {
        let q = format!("IncludeItemTypes=Movie,Series,Video&Limit=2&StartIndex={start}");
        let v = items(&app, &token, &q).await;
        assert_eq!(total(&v), 5, "{q}");
        mixed.extend(ids(&v));
    }
    assert_eq!(
        mixed,
        vec![m.clone(), o.clone(), s.clone(), t1.clone(), t2.clone()]
    );
    let v = items(&app, &token, "IncludeItemTypes=Movie,Series,Video").await;
    let has = |ty: &str| {
        v["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["Type"] == ty)
    };
    assert!(has("Movie") && has("Series"), "混合需含 Movie+Series");
    let v = items(&app, &token, "IncludeItemTypes=Video").await;
    check(&v, &[&m, &o, &t1, &t2], 4);
    // SortBy/Order 反向标题，平局仍按 i.id 升序；按库过滤与越界页总数。
    let q = "IncludeItemTypes=Movie&SortBy=Title&SortOrder=Descending";
    check(&items(&app, &token, q).await, &[&t1, &t2, &o, &m], 4);
    let q = format!("IncludeItemTypes=Movie&ParentId=l-{}", f.lib_a);
    check(&items(&app, &token, &q).await, &[&m, &t1, &t2], 3);
    let q = format!(
        "IncludeItemTypes=Movie&ParentId=l-{}&Limit=1&StartIndex=1",
        f.lib_b
    );
    let v = items(&app, &token, &q).await;
    assert_eq!((ids(&v).len(), total(&v)), (0, 1), "{q}");
    // 显式不支持类型不得退化全量。
    for q in [
        "IncludeItemTypes=BoxSet",
        "IncludeItemTypes=Unknown",
        "IncludeItemTypes=Movie,BoxSet",
    ] {
        let v = items(&app, &token, q).await;
        assert_eq!((ids(&v).len(), total(&v)), (0, 0), "{q}");
    }
    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

/// 第 3 阶段统一列表查询：组合筛选交集、单集补全、严格非法 ID 与旧按库统计。
#[tokio::test]
async fn items_query_intersects_filters_and_rejects_invalid_ids() {
    let state = test_state().await;
    let lib = sample_library();
    Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    let f = seed(&state).await;
    let app = router(state.clone());
    let token = login_token(&app).await;
    let id = |n: i64| format!("i-{n}");
    let (m, s, o, e) = (id(f.movie), id(f.series), id(f.other), id(f.episode));

    // 收藏多类型：显式 Episode 含单集并补全媒体时长；中间页保留总数且按标题+id 排序。
    let q = "IncludeItemTypes=Movie,Series,Episode&Filters=IsFavorite";
    let v = items(&app, &token, q).await;
    assert_eq!(total(&v), 4, "混合收藏覆盖 Movie/Series/Episode");
    let got = ids(&v);
    assert!(got.contains(&e) && got.contains(&m) && got.contains(&s) && got.contains(&o));
    assert_eq!(by_id(&v, &e)["RunTimeTicks"], 1430_i64 * 10_000_000);
    let q = "IncludeItemTypes=Movie,Series&Limit=1&StartIndex=1&Filters=IsFavorite";
    check(&items(&app, &token, q).await, &[&o], 3);

    // 默认收藏（无 IncludeItemTypes）与 Ids 指定单集应含单集（task-23 修 list.rs 前预期红）。
    for q in ["Filters=IsFavorite", "IsFavorite=true"] {
        let v = items(&app, &token, q).await;
        assert_eq!(total(&v), 4, "{q} 默认收藏应含单集");
        assert!(ids(&v).contains(&e), "{q} Items 应含单集");
    }
    let v = items(&app, &token, &format!("Ids={e}")).await;
    check(&v, &[&e], 1);
    assert_eq!(v["Items"][0]["RunTimeTicks"], 1430_i64 * 10_000_000);
    // 显式 Episode+Ids（现行协议）：HTTP 卡片带媒体时长；Store 行补齐季/剧父链。
    let q = format!("IncludeItemTypes=Episode&Ids={e}");
    let v = items(&app, &token, &q).await;
    check(&v, &[&e], 1);
    assert_eq!(v["Items"][0]["RunTimeTicks"], 1430_i64 * 10_000_000);
    let query = ItemQuery {
        user_id: 1,
        item_types: vec![ItemType::Episode],
        ids: vec![f.episode],
        ..Default::default()
    };
    let result = item_store::query_items(&state.db, &query).await.unwrap();
    let row = &result.items[0];
    let chain = (row.series_id, row.series_name.as_deref(), row.file_second);
    assert_eq!(chain, (Some(f.series), Some("Test Show"), Some(1430)));

    // IsPlayed/Filters 与收藏等取交集（显式类型，不依赖默认类型策略）。
    let q = "IncludeItemTypes=Movie,Series,Episode&Filters=IsFavorite,IsPlayed";
    let v = items(&app, &token, q).await;
    check(&v, &[&m, &o], 2);
    let q = "IncludeItemTypes=Movie,Series,Episode&IsFavorite=true&IsPlayed=false";
    let v = items(&app, &token, q).await;
    assert_eq!(total(&v), 2, "收藏且未看 = series+episode");
    let q = "IncludeItemTypes=Movie,Series&Filters=IsUnplayed";
    let v = items(&app, &token, q).await;
    assert_eq!(total(&v), 3, "未看含 series 与 2 部无记录 Tie");
    let q = "IncludeItemTypes=Movie,Series&IsPlayed=true";
    let v = items(&app, &token, q).await;
    check(&v, &[&m, &o], 2);

    // 单维度过滤（同维度 IN 任一命中）。
    let action = format!("GenreIds=g-{}", f.ga);
    let drama = format!("GenreIds=g-{}", f.gd);
    let studio = format!("StudioIds=s-{}", f.studio);
    let person = format!("PersonIds=p-{}", f.actor);
    let cases: [(&str, Vec<&String>, i64); 6] = [
        (&action, vec![&m, &s], 2),
        (&drama, vec![&o], 1),
        (&studio, vec![&m], 1),
        (&person, vec![&m, &s], 2),
        ("Tags=tagA", vec![&m, &s], 2),
        ("Tags=tagA,tagB", vec![&m], 1),
    ];
    for (q, want, n) in cases {
        let v = items(&app, &token, q).await;
        check(&v, &want, n);
    }

    // 多维交集：genre+person+tag 命中 movie/series；叠加 studio 或已看后仅 movie。
    let base = format!("{action}&{person}&Tags=tagA");
    let combos = [
        (format!("Filters=IsFavorite&{base}"), vec![&m, &s]),
        (format!("Filters=IsFavorite&{studio}&{base}"), vec![&m]),
        (format!("Filters=IsFavorite,IsPlayed&{base}"), vec![&m]),
        (format!("Filters=IsFavorite,IsUnplayed&{base}"), vec![&s]),
        (
            format!("Filters=IsFavorite,IsPlayed&{studio}&{base}"),
            vec![&m],
        ),
    ];
    for (q, want) in &combos {
        let v = items(&app, &token, q).await;
        check(&v, want, want.len() as i64);
    }

    // 搜索去尾点叠加收藏/标签；ListItemIds 与 Ids 各自交集。
    let q = "IncludeItemTypes=Movie,Series&SearchTerm=Bunny.&Tags=tagA&Filters=IsFavorite";
    check(&items(&app, &token, q).await, &[&m], 1);
    let q = format!("IncludeItemTypes=Movie&ListItemIds={m},{s}");
    check(&items(&app, &token, &q).await, &[&m], 1);
    let q = format!("Ids={m},{s}&ListItemIds={s},{o}");
    check(&items(&app, &token, &q).await, &[&s], 1);

    // 显式非法/裸 ID 返回空页，绝不退化全量。
    for q in [
        "Ids=42",
        "Ids=i-abc",
        "Ids=i-1,abc",
        "ListItemIds=1,2",
        "PersonIds=abc",
        "PersonIds=p-1,x-2",
        "StudioIds=5",
        "GenreIds=g-1,bad",
    ] {
        let v = items(&app, &token, q).await;
        assert_eq!((ids(&v).len(), total(&v)), (0, 0), "{q}");
    }

    // 按库与收藏组合；旧按库列表 Store 入口回归。
    let q = format!("ParentId=l-{}&Filters=IsFavorite", f.lib_b);
    check(&items(&app, &token, &q).await, &[&o], 1);
    let q = format!("ParentId=l-{}&IncludeItemTypes=Movie", f.lib_a);
    assert_eq!(
        total(&items(&app, &token, &q).await),
        3,
        "lib_a 应含 3 部电影"
    );
    let db = &state.db;
    let movies = item_store::query_items(
        db,
        &ItemQuery {
            user_id: 1,
            item_types: vec![ItemType::Movie],
            library_id: Some(f.lib_a),
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((movies.total, movies.items.len()), (3, 3));
    let series_list = item_store::query_items(
        db,
        &ItemQuery {
            user_id: 1,
            item_types: vec![ItemType::Series],
            library_id: Some(f.lib_a),
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((series_list.total, series_list.items.len()), (1, 1));

    let _ = std::fs::remove_dir_all(std::path::Path::new(&lib).parent().unwrap());
}

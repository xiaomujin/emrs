//! 集成测试：http 直链 302 播放 + 播放审计。
//!
//! 验收标准："挂载网盘可播放，管理面闭环"——网盘驱动已移除，仅保留 http 直链 302。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use emrs_core::config::Config;
use emrs_infra::cache::MemoryCache;
use emrs_infra::db::Db;
use emrs_server::{AppState, router};
use emrs_service::importer::Importer;

const API_KEY: &str = "master-key-1";

async fn test_state() -> AppState {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = emrs_infra::test_support::temp_dir(&format!("cloud-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );

    let cfg = Config {
        emby: emrs_core::config::EmbyConfig {
            server_id: "test-server".into(),
            server_name: "emrs-cloud".into(),
            api_key: API_KEY.into(),
        },
        storage: emrs_core::config::StorageConfig {
            dsn,
            max_connections: 4,
        },
        ..Config::default()
    };

    let db = Db::connect(&cfg.storage).await.unwrap();
    db.migrate().await.unwrap();

    // 播种 admin 后台账号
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
        cfg: Arc::new(cfg.clone()),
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

/// 建一个 STRM 样例库并导入，返回 (app, state)。
async fn import_library(state: &AppState, strm_content: &str, lib_name: &str) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = emrs_infra::test_support::temp_dir(&format!("cloud-lib-{n}"));
    let movies = root.join(lib_name).join("Movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::write(movies.join("Proxy Test (2026).strm"), strm_content).unwrap();

    let importer = Importer::new(state.db.clone());
    let stats = importer.scan(&root.join(lib_name)).await.unwrap();
    assert_eq!(stats.errors, 0, "导入不应有错误");
    assert_eq!(stats.movies, 1, "应导入 1 部电影");
}

fn auth_get(path: &str, token: &str) -> Request<Body> {
    Request::get(path)
        .header("X-Emby-Token", token)
        .body(Body::empty())
        .unwrap()
}

/// 查样例电影的 media uuid。
async fn movie_uuid(state: &AppState) -> String {
    let (uuid,): (String,) = sqlx::query_as("SELECT uuid FROM media_source LIMIT 1")
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    uuid
}

// ---------------------------------------------------------------------------
// 用例 1：http 直链 302 + 缓存
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_direct_302_with_cache() {
    let state = test_state().await;
    import_library(&state, "https://cdn.example.com/bbb-2008.mp4\n", "LibHttp").await;

    let app = router(state.clone());
    let uuid = movie_uuid(&state).await;
    let path = format!("/Videos/{uuid}/stream.mp4");

    // 第一次播放：307 临时重定向到直链
    let res = app.clone().oneshot(auth_get(&path, API_KEY)).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::TEMPORARY_REDIRECT,
        "http 直链应 307"
    );
    let location = res
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert_eq!(location, "https://cdn.example.com/bbb-2008.mp4");

    // 直链缓存命中（cache key 约定 direct:{type}:{url}）
    let cache_key = "direct:url:https://cdn.example.com/bbb-2008.mp4";
    assert_eq!(
        state.cache.get(cache_key).await.as_deref(),
        Some("https://cdn.example.com/bbb-2008.mp4"),
        "TTL 非 0 时直链应写入缓存"
    );

    // 第二次播放：缓存命中仍 307
    let res = app.clone().oneshot(auth_get(&path, API_KEY)).await.unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
}

/// `playback.redirect_cache_ttl_secs = 0`：直链仍 307，但不读取也不写入直链缓存。
#[tokio::test]
async fn http_direct_307_skips_cache_when_ttl_zero() {
    let mut state = test_state().await;
    let mut cfg = (*state.cfg).clone();
    cfg.playback.redirect_cache_ttl_secs = 0;
    state.cfg = Arc::new(cfg);
    import_library(
        &state,
        "https://cdn.example.com/bbb-2008.mp4\n",
        "LibHttpNoCache",
    )
    .await;

    let app = router(state.clone());
    let uuid = movie_uuid(&state).await;
    let path = format!("/Videos/{uuid}/stream.mp4");
    let cache_key = "direct:url:https://cdn.example.com/bbb-2008.mp4";
    // 预置陈旧缓存：TTL 为 0 时不得读取它，仍应回源得到当前直链。
    state
        .cache
        .set(
            cache_key,
            "https://stale.example.com/old.mp4",
            std::time::Duration::from_secs(600),
        )
        .await
        .unwrap();

    let res = app.clone().oneshot(auth_get(&path, API_KEY)).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::TEMPORARY_REDIRECT,
        "TTL 为 0 时直链播放仍应 307"
    );
    assert_eq!(
        res.headers().get("location").and_then(|v| v.to_str().ok()),
        Some("https://cdn.example.com/bbb-2008.mp4"),
        "TTL 为 0 时应跳过缓存直接回源"
    );
    assert_eq!(
        state.cache.get(cache_key).await.as_deref(),
        Some("https://stale.example.com/old.mp4"),
        "TTL 为 0 时不应改写既有缓存"
    );

    // 空缓存下同样不写入。
    state.cache.delete(cache_key).await.unwrap();
    let res = app.oneshot(auth_get(&path, API_KEY)).await.unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert!(
        state.cache.get(cache_key).await.is_none(),
        "TTL 为 0 时不应写入直链缓存"
    );
}

/// 创建本用例独占的临时根目录（进程内序号避免与同前缀用例复用同一目录）。
fn fresh_root(tag: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = emrs_infra::test_support::temp_dir(&format!("cloud-{tag}-{n}"));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// 向 `/Videos/{uuid}/stream.mp4` 发请求，返回状态码、响应头与完整响应体。
async fn stream_request(
    app: &axum::Router,
    method: Method,
    uuid: &str,
    range: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/Videos/{uuid}/stream.mp4"))
        .header("X-Emby-Token", API_KEY);
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    let res = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

/// 取响应头字符串（缺失时返回空串）。
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

/// 对 10 字节真实文件复用同一组 Range 验收：整文件、指定区间、开放区间、后缀、
/// 结束位置裁到 EOF、416 与 HEAD（含 HEAD + Range）。
async fn assert_local_ranges(app: &axum::Router, uuid: &str) {
    // 无 Range：整文件 200，长度 10，实际 10 字节。
    let (status, headers, body) = stream_request(app, Method::GET, uuid, None).await;
    assert_eq!(status, StatusCode::OK, "无 Range 应返回完整文件");
    assert_eq!(header_str(&headers, "content-length"), "10");
    assert_eq!(header_str(&headers, "accept-ranges"), "bytes");
    assert_eq!(body, b"0123456789");

    // bytes=2-4：206 + 精确 3 字节 234（只取请求区间，不能把后续字节一并流出）。
    let (status, headers, body) = stream_request(app, Method::GET, uuid, Some("bytes=2-4")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&headers, "content-range"), "bytes 2-4/10");
    assert_eq!(header_str(&headers, "content-length"), "3");
    assert_eq!(body, b"234", "bytes=2-4 应只返回 234");

    // 开放区间 bytes=7-：到 EOF。
    let (status, headers, body) = stream_request(app, Method::GET, uuid, Some("bytes=7-")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&headers, "content-range"), "bytes 7-9/10");
    assert_eq!(header_str(&headers, "content-length"), "3");
    assert_eq!(body, b"789");

    // 后缀区间 bytes=-3：最后 3 字节。
    let (status, headers, body) = stream_request(app, Method::GET, uuid, Some("bytes=-3")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&headers, "content-range"), "bytes 7-9/10");
    assert_eq!(header_str(&headers, "content-length"), "3");
    assert_eq!(body, b"789");

    // 结束位置超过 EOF：裁到最后一个字节（9）。
    let (status, headers, body) = stream_request(app, Method::GET, uuid, Some("bytes=8-99")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&headers, "content-range"), "bytes 8-9/10");
    assert_eq!(header_str(&headers, "content-length"), "2");
    assert_eq!(body, b"89");

    // 不可满足区间：416 + Content-Range: bytes */10，空响应体。
    for range in ["bytes=10-12", "bytes=99-", "bytes=5-3"] {
        let (status, headers, body) = stream_request(app, Method::GET, uuid, Some(range)).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{range} 应 416");
        assert_eq!(header_str(&headers, "content-range"), "bytes */10");
        assert!(body.is_empty(), "{range} 的 416 不应带响应体");
    }

    // HEAD 无 Range：与 GET 相同的状态/长度头，但无响应体。
    let (status, headers, body) = stream_request(app, Method::HEAD, uuid, None).await;
    assert_eq!(status, StatusCode::OK, "HEAD 整文件应 200");
    assert_eq!(header_str(&headers, "content-length"), "10");
    assert_eq!(header_str(&headers, "accept-ranges"), "bytes");
    assert!(body.is_empty(), "HEAD 不应返回响应体");

    // HEAD + Range：206 与区间头一致，响应体为空。
    let (status, headers, body) = stream_request(app, Method::HEAD, uuid, Some("bytes=2-4")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT, "HEAD Range 应 206");
    assert_eq!(header_str(&headers, "content-range"), "bytes 2-4/10");
    assert_eq!(header_str(&headers, "content-length"), "3");
    assert!(body.is_empty(), "HEAD Range 不应返回响应体");
}

/// 本地 10 字节文件经 `/Videos/{uuid}/stream.mp4` 的 Range/HEAD 验收；
/// 同一组断言复用给本地相对路径 STRM（含 `..` 与 Windows verbatim `file://` 身份）。
#[tokio::test]
async fn local_range_and_relative_strm() {
    // 1) 直扫本地 10 字节 mp4：库内普通绝对路径（不依赖 file:// 解释）。
    let state = test_state().await;
    let root = fresh_root("local-range");
    let lib = root.join("LibLocal");
    let movies = lib.join("Movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::write(movies.join("Range Sample (2026).mp4"), b"0123456789").unwrap();
    let stats = Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    assert_eq!(stats.errors, 0, "本地 mp4 导入不应有错误");
    assert_eq!(stats.movies, 1, "应导入 1 部本地电影");
    let uuid = movie_uuid(&state).await;
    let app = router(state.clone());
    assert_local_ranges(&app, &uuid).await;

    // 2) 同一组断言经本地相对路径 STRM 读同样的 10 字节真实数据。
    //    payload 在库根；strm 在 Movies 子目录用 `../payload.bin` 引用。
    let state = test_state().await;
    let root = fresh_root("relative-strm");
    let lib = root.join("LibStrm");
    let movies = lib.join("Movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::write(lib.join("payload.bin"), b"0123456789").unwrap();
    std::fs::write(
        movies.join("Relative Sample (2026).strm"),
        "../payload.bin\n",
    )
    .unwrap();
    let stats = Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    assert_eq!(stats.errors, 0, "本地相对 STRM 应导入成功");
    assert_eq!(
        stats.movies, 1,
        "应只导入 1 部 STRM 电影（payload.bin 非视频扩展名被忽略）"
    );
    let stored_path: String =
        sqlx::query_scalar("SELECT COALESCE(path, remote_path) FROM media_source LIMIT 1")
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert!(
        stored_path.starts_with("file://"),
        "数据库应保留旧 file:// 身份: {stored_path}"
    );
    let uuid = movie_uuid(&state).await;
    let app = router(state.clone());
    // 先用扫描器产生的真实 uuid 与原始数据库记录验证。
    assert_local_ranges(&app, &uuid).await;

    // 再验证旧库里的标准 Windows file URL + 相对 `..` 兼容性：
    // Windows 为 `file:///D:/.../LibStrm/Movies/../payload.bin`，Unix 为 `file:///.../Movies/../payload.bin`。
    // 真实文件位于 LibStrm/payload.bin，数据库仍保留这种旧 file:// 字符串而不改写为普通路径。
    let canonical_raw = std::fs::canonicalize(&lib).unwrap();
    let canonical = canonical_raw.to_string_lossy().replace('\\', "/");
    let base = canonical.strip_prefix("//?/").unwrap_or(&canonical);
    let standard_uri = if base.starts_with('/') {
        format!("file://{base}/Movies/../payload.bin")
    } else {
        format!("file:///{base}/Movies/../payload.bin")
    };
    sqlx::query("UPDATE media_source SET path = ? WHERE uuid = ?")
        .bind(&standard_uri)
        .bind(&uuid)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_local_ranges(&app, &uuid).await;

    // 扫描器从 verbatim 根生成的旧形式（含 `..`）同样必须可播。
    let verbatim_uri = format!("file://{canonical}/Movies/../payload.bin");
    sqlx::query("UPDATE media_source SET path = ? WHERE uuid = ?")
        .bind(&verbatim_uri)
        .bind(&uuid)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_local_ranges(&app, &uuid).await;
}

/// 以 master API key 读取 JSON 响应并断言 200。
async fn get_json(app: &axum::Router, path: &str) -> serde_json::Value {
    let res = app.clone().oneshot(auth_get(path, API_KEY)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "GET {path} 应返回 200");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("GET {path} 非 JSON: {e}"))
}

/// 多版本外挂字幕：一次批取按来源 id 配对；PlaybackInfo 与详情只带各自来源的字幕，
/// 字幕端点按内部序号返回对应文件，越界或未知来源仍 404。
#[tokio::test]
async fn version_subtitles_batch_and_stream() {
    let state = test_state().await;
    let root = fresh_root("subtitles");
    let lib = root.join("LibSubtitles");
    let movies = lib.join("Movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::write(movies.join("Sub Sample (2026).1080p.mp4"), b"0123456789").unwrap();
    std::fs::write(movies.join("Sub Sample (2026).1080p.zh.srt"), b"1080p-zh").unwrap();
    std::fs::write(movies.join("Sub Sample (2026).2160p.mp4"), b"abcdefghij").unwrap();
    std::fs::write(movies.join("Sub Sample (2026).2160p.en.srt"), b"2160p-en").unwrap();
    let stats = Importer::new(state.db.clone()).scan(&lib).await.unwrap();
    assert_eq!(stats.errors, 0, "本地多版本导入不应有错误");
    assert_eq!(stats.movies, 2, "应导入同一影片的两个版本来源");
    let (item_id,): (i64,) = sqlx::query_as("SELECT id FROM item WHERE type = 'movie'")
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    let (item_count, source_count): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM item WHERE type = 'movie'), \
                (SELECT COUNT(*) FROM media_source WHERE item_id = ?)",
    )
    .bind(item_id)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(
        (item_count, source_count),
        (1, 2),
        "两个版本应同属一个影片条目"
    );
    let item = format!("i-{item_id}");
    let app = router(state.clone());

    let playback = get_json(&app, &format!("/Items/{item}/PlaybackInfo")).await;
    let detail = get_json(&app, &format!("/Users/0/Items/{item}")).await;
    let playback_sources = playback["MediaSources"].as_array().unwrap();
    let detail_sources = detail["MediaSources"].as_array().unwrap();
    let mut streams: Vec<(String, &'static [u8])> = Vec::new();
    for (label, sources) in [("PlaybackInfo", playback_sources), ("详情", detail_sources)] {
        assert_eq!(sources.len(), 2, "{label} 应返回两个版本");
        for source in sources {
            let uuid = source["Id"].as_str().unwrap();
            let name = source["Name"].as_str().unwrap();
            let (expected_sub, expected_body): (&str, &'static [u8]) = if name.contains("1080p") {
                (".zh.srt", b"1080p-zh")
            } else {
                assert!(name.contains("2160p"), "来源名应含版本标记: {name}");
                (".en.srt", b"2160p-en")
            };
            let subs: Vec<_> = source["MediaStreams"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|stream| stream["Type"] == "Subtitle")
                .collect();
            assert_eq!(subs.len(), 1, "{name} 只应带自己的外挂字幕: {subs:?}");
            let sub = subs[0];
            assert_eq!(sub["IsExternal"], true);
            assert_eq!(sub["DeliveryUrl"], format!("/Videos/{uuid}/Subtitles/0"));
            assert!(
                sub["Path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with(expected_sub)),
                "{name} 应配对 {expected_sub}，实际 Path={}",
                sub["Path"]
            );
            if label == "PlaybackInfo" {
                streams.push((uuid.to_string(), expected_body));
            }
        }
    }

    // 两个来源各自独立取字幕：内部序号 0 返回自己的文件字节，越界为 404。
    for (uuid, expected_body) in streams {
        let res = app
            .clone()
            .oneshot(auth_get(&format!("/Videos/{uuid}/Subtitles/0"), API_KEY))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{uuid} 字幕应 200");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], expected_body, "{uuid} 应返回自己的字幕字节");
        let res = app
            .clone()
            .oneshot(auth_get(&format!("/Videos/{uuid}/Subtitles/1"), API_KEY))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "越界字幕序号应 404");
    }
    let res = app
        .oneshot(auth_get(
            "/Videos/00000000-0000-4000-8000-000000000000/Subtitles/0",
            API_KEY,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "未知来源字幕应 404");
}

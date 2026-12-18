//! `PlaybackRouter::resolve_direct` 直链解析 + 缓存行为测试。
//!
//! 原 emrs-core `playback/mod.rs` 内联测试随实现依赖（MemoryCache / Db /
//! DriverRegistry 构造 + HttpDriver 注册）迁至本文件；并覆盖
//! `playback.redirect_cache_ttl_secs` 接入后的 TTL 实际取值与 0 禁用语义。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use emrs_core::cache::{Cache, CacheError};
use emrs_core::cloud::CloudRef;
use emrs_core::playback::{PlayRequest, PlaybackRouter};
use emrs_infra::cache::MemoryCache;
use emrs_infra::cloud::build_registry;

fn cloud_ref(path_type: &str, path_url: &str) -> CloudRef {
    CloudRef {
        path_type: path_type.to_string(),
        path_url: path_url.to_string(),
    }
}

/// 构造一个播放请求；user_id/device 对直链解析无影响。
fn play_req(path_type: &str, path_url: &str) -> PlayRequest {
    PlayRequest {
        cloud_ref: cloud_ref(path_type, path_url),
        user_id: 1,
        device_id: None,
    }
}

/// 直链缓存 key（与实现约定一致）。
fn direct_key(req: &PlayRequest) -> String {
    format!(
        "direct:{}:{}",
        req.cloud_ref.path_type, req.cloud_ref.path_url
    )
}

/// 用默认 driver 注册表构造指定缓存 TTL 的路由。
fn router_with(cache: Arc<dyn Cache>, ttl: Duration) -> PlaybackRouter {
    PlaybackRouter::new(Arc::new(build_registry()), cache, ttl)
}

/// 非 0 TTL：首查回源并写缓存，再查命中缓存。
#[tokio::test]
async fn direct_url_cached() {
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let router = router_with(cache.clone(), Duration::from_secs(600));
    let req = play_req("url", "https://cdn.example.com/a.mp4");

    let first = router.resolve_direct(&req).await.unwrap().unwrap();
    assert_eq!(first, "https://cdn.example.com/a.mp4");

    // 缓存写入验证
    assert_eq!(
        cache.get(&direct_key(&req)).await.as_deref(),
        Some(first.as_str())
    );

    // 再次解析：key 已在缓存（driver 无感知）
    let second = router.resolve_direct(&req).await.unwrap().unwrap();
    assert_eq!(second, first);
}

/// 记录读写次数与写入 TTL 的缓存替身，用来验证 TTL 是否真正传给 Cache。
#[derive(Default)]
struct RecordingCache {
    entries: Mutex<HashMap<String, String>>,
    get_count: Mutex<usize>,
    set_calls: Mutex<Vec<(String, String, Duration)>>,
    delete_count: Mutex<usize>,
}

#[async_trait]
impl Cache for RecordingCache {
    async fn get(&self, key: &str) -> Option<String> {
        *self.get_count.lock().unwrap() += 1;
        self.entries.lock().unwrap().get(key).cloned()
    }

    async fn set(&self, key: &str, value: &str, ttl: Duration) -> Result<(), CacheError> {
        self.entries
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        self.set_calls
            .lock()
            .unwrap()
            .push((key.to_string(), value.to_string(), ttl));
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        *self.delete_count.lock().unwrap() += 1;
        self.entries.lock().unwrap().remove(key);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "recording"
    }
}

/// 写入缓存时的 TTL 取路由配置值；命中缓存后不再回源写入。
#[tokio::test]
async fn configured_ttl_is_used_and_hit_skips_resolve() {
    let cache = Arc::new(RecordingCache::default());
    let req = play_req("http", "https://cdn.example.com/b.mp4");
    let key = direct_key(&req);
    let router = router_with(cache.clone(), Duration::from_secs(7200));

    // 未命中：回源一次，写入时使用配置的 TTL（而非固定常量）。
    let url = router.resolve_direct(&req).await.unwrap().unwrap();
    assert_eq!(url, "https://cdn.example.com/b.mp4");
    {
        let calls = cache.set_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            (key.clone(), url.clone(), Duration::from_secs(7200)),
            "写入缓存必须使用配置的 TTL"
        );
    }

    // 命中：直接返回缓存值，不再回源写入。
    cache
        .entries
        .lock()
        .unwrap()
        .insert(key, "https://cached.example.com/x.mp4".to_string());
    let hit = router.resolve_direct(&req).await.unwrap().unwrap();
    assert_eq!(hit, "https://cached.example.com/x.mp4");
    assert_eq!(*cache.get_count.lock().unwrap(), 2);
    assert_eq!(cache.set_calls.lock().unwrap().len(), 1);
}

/// TTL 为 0 时既不读取既有缓存，也不写入新值。
#[tokio::test]
async fn zero_ttl_neither_reads_nor_writes_cache() {
    let cache = Arc::new(RecordingCache::default());
    let req = play_req("url", "https://cdn.example.com/zero.mp4");
    let key = direct_key(&req);
    // 预置一个陈旧值：若读取了缓存就会返回它。
    cache
        .entries
        .lock()
        .unwrap()
        .insert(key.clone(), "https://stale.example.com/old.mp4".to_string());

    let router = router_with(cache.clone(), Duration::ZERO);
    let url = router.resolve_direct(&req).await.unwrap().unwrap();

    assert_eq!(
        url, "https://cdn.example.com/zero.mp4",
        "TTL 为 0 时应直接回源"
    );
    assert_eq!(
        *cache.get_count.lock().unwrap(),
        0,
        "TTL 为 0 时不应读取缓存"
    );
    assert!(
        cache.set_calls.lock().unwrap().is_empty(),
        "TTL 为 0 时不应写入缓存"
    );
    assert_eq!(
        cache.entries.lock().unwrap().get(&key).map(String::as_str),
        Some("https://stale.example.com/old.mp4"),
        "既有缓存值不应被改写或删除"
    );

    // 空缓存同样保持不写入。
    let empty = Arc::new(RecordingCache::default());
    let router = router_with(empty.clone(), Duration::ZERO);
    let req2 = play_req("url", "https://cdn.example.com/zero2.mp4");
    assert_eq!(
        router.resolve_direct(&req2).await.unwrap().unwrap(),
        "https://cdn.example.com/zero2.mp4"
    );
    assert!(empty.set_calls.lock().unwrap().is_empty());
    assert!(empty.entries.lock().unwrap().is_empty());
}

/// 极大 TTL 写入内存缓存溢出时只返回错误，直链解析仍成功返回且不 panic。
#[tokio::test]
async fn huge_ttl_still_resolves_direct() {
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let router = router_with(cache.clone(), Duration::from_secs(u64::MAX));
    let req = play_req("url", "https://cdn.example.com/huge.mp4");

    let url = router.resolve_direct(&req).await.unwrap().unwrap();
    assert_eq!(url, "https://cdn.example.com/huge.mp4");
    assert!(
        cache.get(&direct_key(&req)).await.is_none(),
        "过期时间无法表示的条目不应留在缓存中"
    );
}

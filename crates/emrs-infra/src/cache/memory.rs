//! 内存缓存实现：moka future cache + 每条目 TTL + 总字节上限。

use std::time::{Duration, Instant};

use async_trait::async_trait;
use moka::Expiry;
use moka::future::Cache as MokaCache;

use emrs_core::cache::{Cache, CacheError};

/// 内存缓存默认容量上限（16 MiB，按 key 与 value 的字节数求和）。
const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// 值 + 过期时间点；moka Expiry 负责清理，get 时再校验兜底。
#[derive(Clone)]
struct Entry {
    value: String,
    expires_at: Instant,
}

struct TtlExpiry;

impl Expiry<String, Entry> for TtlExpiry {
    /// 新建条目按 Entry 记录的截止时间设置 TTL。
    fn expire_after_create(&self, _key: &String, value: &Entry, now: Instant) -> Option<Duration> {
        Some(value.expires_at.saturating_duration_since(now))
    }

    /// 覆盖同一 key 时按新 Entry 的截止时间重新计算 TTL，不沿用旧条目的剩余时间。
    fn expire_after_update(
        &self,
        _key: &String,
        value: &Entry,
        now: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.expires_at.saturating_duration_since(now))
    }
}

/// 进程内缓存：单条 TTL 到期即不可见，总字节数超过上限时由 moka 淘汰旧条目。
pub struct MemoryCache {
    inner: MokaCache<String, Entry>,
}

impl MemoryCache {
    /// 使用默认上限（[`DEFAULT_MAX_BYTES`]）创建内存缓存。
    pub fn new() -> Self {
        Self::with_max_bytes(DEFAULT_MAX_BYTES)
    }

    /// 创建以 `max_bytes` 为总字节上限的内存缓存。
    ///
    /// 权重为 key 字节数加 value 字节数（至少 1）；超限时由 moka 淘汰条目回到上限内。
    /// 0 按 1 字节处理，避免构造出无法容纳任何条目的缓存。
    pub fn with_max_bytes(max_bytes: u64) -> Self {
        let inner = MokaCache::builder()
            .max_capacity(max_bytes.max(1))
            .weigher(|key: &String, entry: &Entry| -> u32 {
                let weight = key.len().saturating_add(entry.value.len());
                u32::try_from(weight).unwrap_or(u32::MAX).max(1)
            })
            .expire_after(TtlExpiry)
            .build();
        Self { inner }
    }
}

impl Default for MemoryCache {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Cache for MemoryCache {
    async fn get(&self, key: &str) -> Option<String> {
        let entry = self.inner.get(key).await?;
        (Instant::now() < entry.expires_at).then(|| entry.value.clone())
    }

    /// 写入或覆盖条目；`ttl` 过大导致截止时间溢出时返回 [`CacheError::Backend`] 且不写入。
    async fn set(&self, key: &str, value: &str, ttl: Duration) -> Result<(), CacheError> {
        // 配置里的 TTL 是 u64 秒，极端值无法与当前时刻相加：此时报错而不是 panic。
        let expires_at = Instant::now().checked_add(ttl).ok_or_else(|| {
            CacheError::Backend(format!("缓存 TTL 过大，无法计算过期时间: {ttl:?}"))
        })?;
        self.inner
            .insert(
                key.to_string(),
                Entry {
                    value: value.to_string(),
                    expires_at,
                },
            )
            .await;
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        self.inner.invalidate(key).await;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_get_delete_roundtrip() {
        let c = MemoryCache::new();
        c.set("k", "v", Duration::from_secs(60)).await.unwrap();
        assert_eq!(c.get("k").await.as_deref(), Some("v"));
        c.delete("k").await.unwrap();
        assert!(c.get("k").await.is_none());
    }

    #[tokio::test]
    async fn ttl_expires() {
        let c = MemoryCache::new();
        c.set("k", "v", Duration::from_millis(30)).await.unwrap();
        assert_eq!(c.get("k").await.as_deref(), Some("v"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(c.get("k").await.is_none(), "过期条目应不可见");
    }

    #[tokio::test]
    async fn overwrite_updates_value() {
        let c = MemoryCache::new();
        c.set("k", "1", Duration::from_secs(60)).await.unwrap();
        c.set("k", "2", Duration::from_secs(60)).await.unwrap();
        assert_eq!(c.get("k").await.as_deref(), Some("2"));
    }

    /// 同一 key 覆盖写入后以新 TTL 为准，不被旧到期时间提前淘汰。
    #[tokio::test]
    async fn overwrite_refreshes_expiry() {
        let c = MemoryCache::new();
        c.set("k", "old", Duration::from_millis(50)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        c.set("k", "new", Duration::from_secs(1)).await.unwrap();
        // 已超过旧 TTL（50ms）：若沿用旧截止时间，条目会在此刻前消失。
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            c.get("k").await.as_deref(),
            Some("new"),
            "覆盖写入应刷新到期时间"
        );
    }

    /// 极端 TTL 无法与当前时刻相加时返回错误而不是 panic，且不破坏既有值。
    #[tokio::test]
    async fn huge_ttl_returns_error_without_panic() {
        let c = MemoryCache::new();
        c.set("k", "old", Duration::from_secs(60)).await.unwrap();

        let too_big = Duration::from_secs(u64::MAX);
        assert!(
            Instant::now().checked_add(too_big).is_none(),
            "该 TTL 应无法表示"
        );
        let result = c.set("k", "new", too_big).await;
        assert!(
            matches!(&result, Err(CacheError::Backend(_))),
            "溢出应返回 CacheError: {result:?}"
        );
        assert_eq!(
            c.get("k").await.as_deref(),
            Some("old"),
            "溢出写入不应覆盖旧值"
        );
    }

    /// 写入超过上限后，字节数与条数都受限，且仍保留可命中的条目。
    #[tokio::test]
    async fn max_bytes_bounds_cache_size() {
        // 每条 key(2) + value(14) = 16 字节；64 字节上限最多容纳 4 条。
        let c = MemoryCache::with_max_bytes(64);
        for i in 0..16u32 {
            let key = format!("k{i}");
            let value = format!("{i:014}");
            c.inner
                .insert(
                    key,
                    Entry {
                        value,
                        expires_at: Instant::now() + Duration::from_secs(60),
                    },
                )
                .await;
            c.inner.run_pending_tasks().await;
            assert!(
                c.inner.weighted_size() <= 64,
                "缓存字节数应在上限内，实际 {}",
                c.inner.weighted_size()
            );
            assert!(
                c.inner.entry_count() <= 4,
                "缓存条数应在上限内，实际 {}",
                c.inner.entry_count()
            );
        }
        // 达到上限后仍保留可命中的条目，且命中返回写入时的值。
        let (key, entry) = c.inner.iter().next().expect("应保留至少一条缓存");
        assert_eq!(
            c.get(key.as_str()).await.as_deref(),
            Some(entry.value.as_str())
        );
    }
}

//! 播放后端：直链解析（PlaybackRouter）+ Ticket 短票据。
//!
//! - `PlaybackRouter::resolve_direct`：调 driver 签发直链（按配置 TTL 使用 Cache）→ 307 Location
//! - `ticket`：短票据（jwt）自校验播放
//!
//! `PlaybackRouter`（直链解析 + 缓存读写）只依赖 Cache/Driver trait，属 emrs-core；
//! 缓存实现（memory/redis/valkey）在 emrs-infra，本地文件取流在 emrs-server。

mod local;
pub mod progress;
pub mod ticket;

pub use local::local_file_path;

use std::sync::Arc;
use std::time::Duration;

use crate::cache::Cache;
use crate::cloud::{CloudRef, DriverRegistry, ResolvedSource};

/// 默认播放票据 TTL（6 小时）：`playback.ticket_ttl_secs` 缺省或非正数时的回退值。
/// 实际签发值由 [`ticket_ttl_secs`] 按「配置下限、时长 + 1h」取大计算。
/// 与直链解析结果缓存 TTL 解耦——票据在每个 `/s/{ticket}` 请求上重新校验，
/// 本地播放器会发多次 Range，TTL 过短会在播放中途 403。
pub const PLAYBACK_TICKET_TTL: Duration = Duration::from_secs(6 * 3600);

/// 计算播放票据实际有效期（秒）。
///
/// `configured_secs` 来自 `playback.ticket_ttl_secs`：正数作为下限，非正数回退为
/// 默认 [`PLAYBACK_TICKET_TTL`]（6 小时）。已知媒体时长时再与「时长 + 1 小时」取大，
/// 保证长片播放到结尾前票据不会过期；未知或非正时长不参与。计算全程饱和，不会溢出。
pub fn ticket_ttl_secs(configured_secs: i64, media_duration_secs: Option<i64>) -> u64 {
    let configured_floor = u64::try_from(configured_secs)
        .ok()
        .filter(|&secs| secs > 0)
        .unwrap_or(PLAYBACK_TICKET_TTL.as_secs());
    let duration_floor = media_duration_secs
        .and_then(|secs| u64::try_from(secs).ok())
        .filter(|&secs| secs > 0)
        .map_or(0, |secs| secs.saturating_add(3600));
    configured_floor.max(duration_floor)
}

/// 播放请求。
#[derive(Debug, Clone)]
pub struct PlayRequest {
    pub cloud_ref: CloudRef,
    pub user_id: i64,
    pub device_id: Option<String>,
}

/// 播放后端错误。
#[derive(Debug, thiserror::Error)]
pub enum PlayError {
    #[error("未找到媒体")]
    NotFound,
    #[error("禁止访问")]
    Forbidden,
    #[error("上游错误: {status}")]
    Upstream { status: u16 },
    #[error("内部错误: {0}")]
    Internal(#[from] anyhow::Error),
}

/// 播放后端路由：解析直链，并按 [`Self::redirect_cache_ttl`] 读写直链缓存。
pub struct PlaybackRouter {
    pub drivers: Arc<DriverRegistry>,
    pub cache: Arc<dyn Cache>,
    /// 直链解析结果的缓存 TTL；为 0 时既不读取也不写入缓存。
    pub redirect_cache_ttl: Duration,
}

impl PlaybackRouter {
    /// 创建路由；`redirect_cache_ttl` 取自 `playback.redirect_cache_ttl_secs`，
    /// 为 0 时表示禁用直链缓存。
    pub fn new(
        drivers: Arc<DriverRegistry>,
        cache: Arc<dyn Cache>,
        redirect_cache_ttl: Duration,
    ) -> Self {
        Self {
            drivers,
            cache,
            redirect_cache_ttl,
        }
    }

    /// 解析直链（用于 307 重定向）。
    ///
    /// TTL 非 0 时命中 Cache 直接返回，miss 时调 driver 并写缓存；
    /// TTL 为 0 时不读取也不写入缓存。
    pub async fn resolve_direct(&self, req: &PlayRequest) -> Result<Option<String>, PlayError> {
        let cache_key = direct_cache_key(&req.cloud_ref);
        let use_cache = !self.redirect_cache_ttl.is_zero();
        if use_cache && let Some(hit) = self.cache.get(&cache_key).await {
            return Ok(Some(hit));
        }

        let resolved = self
            .drivers
            .resolve(&req.cloud_ref)
            .await
            .map_err(|e| PlayError::Internal(anyhow::anyhow!("driver resolve failed: {e}")))?;

        match resolved {
            Some(ResolvedSource::Direct(url)) => {
                if use_cache
                    && let Err(e) = self
                        .cache
                        .set(&cache_key, &url, self.redirect_cache_ttl)
                        .await
                {
                    tracing::warn!(error = %e, "direct url cache set failed");
                }
                Ok(Some(url))
            }
            None => Ok(None),
        }
    }
}

/// 直链缓存 key：`direct:{path_type}:{path_url}`。
fn direct_cache_key(r: &CloudRef) -> String {
    format!("direct:{}:{}", r.path_type, r.path_url)
}

// 注：`resolve_direct` 的缓存命中行为测试随实现依赖（MemoryCache / Db /
// DriverRegistry 构造）迁至 emrs-infra `tests/playback_direct.rs`。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_ttl_uses_configured_floor_and_falls_back_for_invalid() {
        assert_eq!(ticket_ttl_secs(120, None), 120);
        assert_eq!(ticket_ttl_secs(24 * 3600, None), 24 * 3600);
        assert_eq!(ticket_ttl_secs(0, None), PLAYBACK_TICKET_TTL.as_secs());
        assert_eq!(ticket_ttl_secs(-1, None), PLAYBACK_TICKET_TTL.as_secs());
    }

    #[test]
    fn ticket_ttl_extends_for_known_media_duration_without_overflow() {
        // 2 小时影片 + 1 小时缓冲，即使配置下限更小也不截断。
        assert_eq!(ticket_ttl_secs(120, Some(7200)), 10_800);
        // 已知时长本身很长时取「时长 + 1h」。
        assert_eq!(ticket_ttl_secs(3600, Some(24 * 3600)), 25 * 3600);
        // 极端值饱和到 u64 上限内，不因加法溢出。
        let max = i64::MAX as u64;
        assert_eq!(ticket_ttl_secs(i64::MAX, Some(i64::MAX)), max + 3600);
        assert_eq!(ticket_ttl_secs(i64::MAX, None), max);
        // 未知或非正时长不参与。
        assert_eq!(ticket_ttl_secs(120, Some(0)), 120);
        assert_eq!(ticket_ttl_secs(120, Some(-100)), 120);
    }
}

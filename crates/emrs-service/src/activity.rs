//! 轻量播放活动跟踪：按用户 × 设备 × 条目识别尚未停止的上报。
//!
//! `Playing` / `Progress` 有效且写成功后续期，`Stopped` 立即移除；超过 TTL 未续期的条目在下次访问时淘汰，
//! 容量满时淘汰最久未续期的条目。状态只保存在进程内存，由 Server 按 Router 实例经 axum
//! `Extension<Arc<Activity>>` 注入，不使用全局变量，也不新增数据库迁移。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 默认活动过期时间：客户端通常每 10 秒上报一次进度，连续 2 分钟无上报视为已离开。
pub const DEFAULT_TTL: Duration = Duration::from_secs(120);

/// 默认最多跟踪的活动数，避免异常客户端无限占用内存。
pub const DEFAULT_CAPACITY: usize = 1024;

/// 活动标识：同一用户、同一设备、同一条目视为一个播放活动。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActivityKey {
    /// 用户 id。
    pub user_id: i64,
    /// 客户端设备 id（来自认证上下文）。
    pub device_id: String,
    /// 播放条目 id。
    pub item_id: i64,
}

impl ActivityKey {
    /// 构造活动标识；`device_id` 为认证上下文中的设备 id。
    pub fn new(user_id: i64, device_id: impl Into<String>, item_id: i64) -> Self {
        Self {
            user_id,
            device_id: device_id.into(),
            item_id,
        }
    }
}

/// 有界内存活动表；由调用方用 `Arc` 包裹后注入 Router。
pub struct Activity {
    entries: Mutex<HashMap<ActivityKey, Instant>>,
    ttl: Duration,
    capacity: usize,
    /// 单调时钟读数来源；默认 [`Instant::now`]，测试可注入可控时钟。
    now: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity {
    /// 使用默认 TTL 与容量创建活动表。
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_TTL, DEFAULT_CAPACITY)
    }

    /// 使用指定过期时间与最大条目数创建活动表（容量至少为 1）。
    pub fn with_limits(ttl: Duration, capacity: usize) -> Self {
        Self::with_clock(ttl, capacity, Instant::now)
    }

    /// 使用指定过期时间、容量与单调时钟读数创建活动表。
    /// 生产传 [`Instant::now`]；测试可注入可控时钟推进时间，无需真实睡眠。
    pub fn with_clock<F>(ttl: Duration, capacity: usize, now: F) -> Self
    where
        F: Fn() -> Instant + Send + Sync + 'static,
    {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            capacity: capacity.max(1),
            now: Box::new(now),
        }
    }

    /// 记录 Playing / Progress：新建或续期活动；容量已满时先淘汰过期条目，再淘汰最旧条目。
    pub fn touch(&self, key: ActivityKey) {
        let now = (self.now)();
        let mut entries = self.lock();
        Self::prune(&mut entries, now, self.ttl);
        if !entries.contains_key(&key) {
            while entries.len() >= self.capacity {
                let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, seen)| **seen)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                entries.remove(&oldest);
            }
        }
        entries.insert(key, now);
    }

    /// 记录 Stopped：立即移除活动，不存在也无妨。
    pub fn end(&self, key: &ActivityKey) {
        self.lock().remove(key);
    }

    /// 某用户在某设备上当前仍活跃的条目 id 集合（读取时顺带淘汰过期条目）。
    pub fn active_items(&self, user_id: i64, device_id: &str) -> HashSet<i64> {
        let now = (self.now)();
        let mut entries = self.lock();
        Self::prune(&mut entries, now, self.ttl);
        entries
            .keys()
            .filter(|key| key.user_id == user_id && key.device_id == device_id)
            .map(|key| key.item_id)
            .collect()
    }

    /// 某个活动当前是否仍有效（读取时顺带淘汰过期条目）。
    pub fn is_active(&self, key: &ActivityKey) -> bool {
        let now = (self.now)();
        let mut entries = self.lock();
        Self::prune(&mut entries, now, self.ttl);
        entries.contains_key(key)
    }

    /// 取活动表锁；持锁线程 panic 后仍复用内部数据，避免一次异常让全部会话失效。
    fn lock(&self) -> MutexGuard<'_, HashMap<ActivityKey, Instant>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 移除超过 TTL 未续期的条目（时间回退时 `saturating_duration_since` 返回 0，不会误淘汰）。
    fn prune(entries: &mut HashMap<ActivityKey, Instant>, now: Instant, ttl: Duration) {
        entries.retain(|_, seen| now.saturating_duration_since(*seen) < ttl);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// 构造可手动推进时间（毫秒偏移）的活动表，返回 (Activity, 偏移句柄)。
    fn manual(ttl: Duration, capacity: usize) -> (Activity, Arc<AtomicU64>) {
        let shift = Arc::new(AtomicU64::new(0));
        let reader = shift.clone();
        let clock = move || Instant::now() + Duration::from_millis(reader.load(Ordering::SeqCst));
        (Activity::with_clock(ttl, capacity, clock), shift)
    }

    #[test]
    fn activity_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Activity>();
    }

    #[test]
    fn stopped_removes_immediately_and_key_includes_user_device_item() {
        let activity = Activity::new();
        let key = ActivityKey::new(1, "dev-a", 10);
        activity.touch(key.clone());
        assert!(activity.is_active(&key));
        assert_eq!(activity.active_items(1, "dev-a"), HashSet::from([10]));
        assert!(activity.active_items(1, "dev-b").is_empty(), "设备隔离");
        assert!(activity.active_items(2, "dev-a").is_empty(), "用户隔离");

        activity.end(&key);
        assert!(!activity.is_active(&key), "Stopped 后立即结束");
        assert!(activity.active_items(1, "dev-a").is_empty());
        activity.end(&key); // 重复停止无副作用
    }

    #[test]
    fn expired_entries_are_evicted_on_access() {
        let (activity, shift) = manual(Duration::from_millis(20), 8);
        let key = ActivityKey::new(1, "dev-a", 10);
        activity.touch(key.clone());
        assert!(activity.is_active(&key));
        shift.fetch_add(21, Ordering::SeqCst);
        assert!(
            activity.active_items(1, "dev-a").is_empty(),
            "超过 TTL 未续期应自动淘汰"
        );
        assert!(!activity.is_active(&key));
    }

    #[test]
    fn capacity_evicts_the_oldest_entry() {
        let (activity, shift) = manual(Duration::from_secs(60), 2);
        let first = ActivityKey::new(1, "dev-a", 1);
        let second = ActivityKey::new(1, "dev-a", 2);
        let third = ActivityKey::new(1, "dev-a", 3);
        activity.touch(first.clone());
        shift.fetch_add(1, Ordering::SeqCst);
        activity.touch(second.clone());
        shift.fetch_add(1, Ordering::SeqCst);
        activity.touch(third.clone());
        assert!(!activity.is_active(&first), "容量满时淘汰最旧条目");
        assert!(activity.is_active(&second));
        assert!(activity.is_active(&third));
        assert_eq!(activity.active_items(1, "dev-a"), HashSet::from([2, 3]));
    }
}

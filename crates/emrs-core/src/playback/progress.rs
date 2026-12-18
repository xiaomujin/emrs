//! 播放进度上报的纯计算：ticks → 毫秒换算与 80% 终态判定。
//!
//! 上层负责把 JSON 中缺失/非整数/负数的 `PositionTicks` 视为无效；本模块只接收整数并拒绝负值，
//! 避免无效上报被折算成 0 覆盖已有进度。

/// 每毫秒对应的 Emby ticks（1 tick = 100ns）。
pub const TICKS_PER_MILLISECOND: i64 = 10_000;

/// 将上报的 `PositionTicks` 换算为毫秒；负数视为无效并返回 `None`，明确的 0 返回 `Some(0)`。
pub fn ticks_to_ms(position_ticks: i64) -> Option<i64> {
    if position_ticks < 0 {
        None
    } else {
        Some(position_ticks / TICKS_PER_MILLISECOND)
    }
}

/// 以「已播放 ≥ 总时长 80%」判定终态。
///
/// 时长未知（`runtime_ticks ≤ 0`）或位置为负时返回 `false`。
/// 交叉相乘使用 `u128`，避免 `runtime_ticks * 8` 在极大时长下溢出。
pub fn reached_completion(position_ticks: i64, runtime_ticks: i64) -> bool {
    if position_ticks < 0 || runtime_ticks <= 0 {
        return false;
    }
    u128::from(position_ticks as u64) * 10 >= u128::from(runtime_ticks as u64) * 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_to_ms_keeps_zero_and_rejects_negative() {
        assert_eq!(ticks_to_ms(0), Some(0));
        assert_eq!(ticks_to_ms(10_000), Some(1));
        assert_eq!(ticks_to_ms(19_999), Some(1));
        assert_eq!(ticks_to_ms(-1), None);
        assert_eq!(ticks_to_ms(i64::MIN), None);
    }

    #[test]
    fn completion_threshold_is_exactly_eighty_percent() {
        let runtime = 10_000_000_000_i64;
        assert!(!reached_completion(7_990_000_000, runtime));
        assert!(reached_completion(8_000_000_000, runtime));
        assert!(reached_completion(8_000_000_001, runtime));
        assert!(!reached_completion(runtime - 1, 0), "时长未知不算看完");
        assert!(!reached_completion(-1, runtime), "负位置不算看完");
    }

    #[test]
    fn completion_does_not_overflow_on_huge_ticks() {
        // runtime_ticks * 8 会溢出 i64，u128 交叉相乘仍能给出正确的终态。
        assert!(reached_completion(i64::MAX, i64::MAX / 8 + 1));
        assert!(!reached_completion(i64::MAX / 2, i64::MAX));
        assert!(reached_completion(i64::MAX, i64::MAX));
    }
}

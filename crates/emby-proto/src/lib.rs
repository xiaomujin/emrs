//! Emby 协议原语 crate：时间格式化（7 位小数秒）、命名空间 ItemId、共享 DTO
//! base 与响应壳。全部为纯 serde 类型与无副作用函数，不依赖本项目任何其它 crate。
//!
//! - [`format_time`] / [`format_time_now`] / [`DEFAULT_TIME`]：Emby 时间格式（本文件）
//! - [`parse_item_id`] / [`parse_id`] / [`IdKind`] 等：ID 编解码，见 [`id`]
//! - [`BaseItemDto`] / [`ImageTagsDto`] 等：多接口复用的 flatten 字段组，见 [`base`]
//! - [`ViewsUserData`]：统一 UserData 响应类型（`From<DB 行>` 转换在业务侧实现）
//! - [`ItemsResponse`] / [`ItemsCounts`]：列表端点响应壳
//! - [`SystemInfoDto`] 等：`/System/Info` 系列响应，见 [`system`]

mod base;
mod id;
mod person;
mod system;
mod userdata;
mod wrappers;

pub use base::*;
pub use id::*;
pub use person::*;
pub use system::*;
pub use userdata::*;
pub use wrappers::*;

use chrono::{SecondsFormat, Utc};

/// Emby 零值时间。
pub const DEFAULT_TIME: &str = "0001-01-01T00:00:00.0000000Z";

/// Emby 期望的 ISO8601：UTC + 固定 7 位小数秒 + Z；闰秒由 Chrono 输出 `:60`，
/// 亚 100ns 部分直接截断。
pub fn format_time(t: chrono::DateTime<Utc>) -> String {
    let mut formatted = t.to_rfc3339_opts(SecondsFormat::Nanos, true);
    // `use_z = true` 且固定 `Nanos`：末尾恒为 ASCII 的两位多余纳秒 + `Z`（闰秒的
    // `:60` 也由 Chrono 正确呈现），因此裁掉末 3 字节不会切断 UTF-8 字符。
    formatted.truncate(formatted.len() - 3);
    formatted.push('Z');
    formatted
}

pub fn format_time_now() -> String {
    format_time(Utc::now())
}

/// 解析纯数字 ItemId：返回正整数 id。
/// ItemId 不再带类型前缀，类型由路由层按 `item.type` 列查回。
pub fn parse_item_id(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|&id| id > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 固定时间覆盖整秒、前导零、非整秒与亚 100ns 截断，输出始终七位小数。
    #[test]
    fn time_format_fixed_100ns_truncation() {
        use chrono::{TimeZone, Timelike};
        let second = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        let at_nanos = |nanos| second.with_nanosecond(nanos).unwrap();
        assert_eq!(format_time(second), "2026-01-02T03:04:05.0000000Z");
        assert_eq!(
            format_time(at_nanos(1_234_567)),
            "2026-01-02T03:04:05.0012345Z"
        );
        assert_eq!(
            format_time(at_nanos(123_456_789)),
            "2026-01-02T03:04:05.1234567Z"
        );
        assert_eq!(format_time(at_nanos(99)), "2026-01-02T03:04:05.0000000Z");
        assert_eq!(
            format_time(at_nanos(999_999_999)),
            "2026-01-02T03:04:05.9999999Z"
        );
    }

    /// 闰秒由 Chrono 用纳秒 ≥ 1_000_000_000 表示，应按 RFC3339 输出 `:60` 且仍截断为七位小数。
    #[test]
    fn time_format_keeps_leap_second_with_seven_frac_digits() {
        use chrono::{TimeZone, Timelike};
        let leap = Utc
            .with_ymd_and_hms(2016, 12, 31, 23, 59, 59)
            .unwrap()
            .with_nanosecond(1_123_456_789)
            .unwrap();
        assert_eq!(format_time(leap), "2016-12-31T23:59:60.1234567Z");
    }

    #[test]
    fn parse_item_id_numeric() {
        assert_eq!(parse_item_id("42"), Some(42));
        assert_eq!(parse_item_id("  7 "), Some(7));
        assert_eq!(parse_item_id("0"), None);
        assert_eq!(parse_item_id("-1"), None);
        assert_eq!(parse_item_id("x-1"), None);
        assert_eq!(parse_item_id(""), None);
    }
}

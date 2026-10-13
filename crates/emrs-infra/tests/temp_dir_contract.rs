//! `test_support` 的契约测试。
//!
//! 回归背景：集成测试的临时库目录曾只用 `emrs-{prefix}-{pid}` 命名。Windows 上
//! pid 会被复用，`%TEMP%` 里上一轮运行遗留的同名目录仍在时，`?mode=rwc` 会
//! 直接打开旧库 → UNIQUE 约束冲突 → 整条套件偶发失败。
//! 目录名必须再带一个「本轮运行」独有的成分，且历史遗留目录要被清理掉。

use std::time::Duration;

use emrs_infra::test_support::{run_token, sweep_stale, temp_dir};

/// 同一进程内同 prefix 必须恒定（多个阶段要复用同一个库），
/// 但名字不能只由 pid 决定——pid 会被复用，必须还有第二个本轮独有的成分。
#[test]
fn directory_name_carries_run_marker() {
    let a = temp_dir("run-marker");
    let b = temp_dir("run-marker");
    assert_eq!(a, b, "同一进程内同 prefix 必须恒定");

    let name = a.file_name().unwrap().to_string_lossy().into_owned();
    let stem = name
        .strip_prefix("emrs-run-marker-")
        .expect("命名前缀应为 emrs-{prefix}-");
    assert_ne!(
        stem,
        std::process::id().to_string(),
        "目录名不能只由 pid 决定：pid 复用会打开上一轮遗留的旧库"
    );
    assert!(
        name.ends_with(run_token()),
        "目录名应以本轮运行标记结尾：{name}"
    );
}

/// 清理契约：够老的遗留目录删掉、未到期的不动、本轮自己的目录永远不删。
/// 三种情形放在同一个测试里串行验证，避免并行执行时互相清掉对方造的目录。
#[test]
fn sweep_removes_only_stale_directories() {
    let mk = |tag: &str| {
        let dir = std::env::temp_dir().join(format!("emrs-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let stale = mk("sweep-victim");
    let fresh = mk("sweep-keeper");
    let current = temp_dir("sweep-current");
    std::fs::create_dir_all(&current).unwrap();

    // 把 stale 的 mtime 拨到 2 小时前（阈值是 1 小时）
    let two_hours_ago = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(2 * 3600),
    );
    filetime::set_file_mtime(&stale, two_hours_ago).unwrap();

    sweep_stale(Duration::from_secs(3600));

    assert!(!stale.exists(), "超过阈值的遗留目录应被清理");
    assert!(fresh.exists(), "未到阈值的目录不应被清理");
    assert!(current.exists(), "本轮运行的目录永远不清理");

    let _ = std::fs::remove_dir_all(&fresh);
    let _ = std::fs::remove_dir_all(&current);
}

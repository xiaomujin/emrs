//! `test_support` 的契约测试：回归 pid 复用撞旧库，并收紧清理边界。
//!
//! 所有带旧 mtime 的样本都造在 `tempfile::TempDir` 夹具内，只触及夹具根下的
//! 专属产物目录 `emrs-test-artifacts-v1`，不在真实系统临时根造待清理数据。

use std::path::Path;
use std::time::{Duration, SystemTime};

use emrs_infra::test_support::{run_token, sweep_stale_in, temp_dir};

/// 契约阈值：1 小时。
const MAX_AGE: Duration = Duration::from_secs(3600);

/// 创建目录（含父目录）。
fn make_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
}

/// 把路径的 mtime 拨到两小时前，超过契约阈值。
fn make_stale(path: &Path) {
    let when = SystemTime::now() - Duration::from_secs(2 * 3600);
    filetime::set_file_mtime(path, filetime::FileTime::from_system_time(when)).unwrap();
}

/// 同进程同 prefix 恒定；名字不能只由 pid 决定，且必须位于专属子目录内。
#[test]
fn directory_name_carries_run_marker() {
    let a = temp_dir("run-marker");
    assert_eq!(a, temp_dir("run-marker"), "同一进程内同 prefix 必须恒定");

    let expected_parent = std::env::temp_dir().join("emrs-test-artifacts-v1");
    assert_eq!(a.parent(), Some(expected_parent.as_path()));
    let name = a.file_name().unwrap().to_string_lossy().into_owned();
    let stem = name
        .strip_prefix("emrs-run-marker-")
        .expect("命名前缀应为 emrs-{prefix}-");
    assert_ne!(stem, std::process::id().to_string(), "不能只由 pid 决定");
    assert!(name.ends_with(run_token()), "应以本轮标记结尾：{name}");
}

/// 清理契约：在独立夹具根内覆盖 stale/fresh/current、不符合格式的条目与根外样本。
#[test]
fn sweep_removes_only_stale_directories() {
    let fixture = tempfile::tempdir().unwrap();
    let temp_root = fixture.path();
    let root = temp_root.join("emrs-test-artifacts-v1");
    make_dir(&root);
    let pid = std::process::id();
    let artifact = |tag: &str, token: &str| root.join(format!("emrs-{tag}-{pid}-{token}"));
    let other = "ffffffffffffffff";

    let stale = artifact("sweep-victim", other);
    make_dir(&stale);
    std::fs::write(stale.join("old.db"), b"stale").unwrap();
    let fresh = artifact("sweep-keeper", other);
    make_dir(&fresh);
    // 本轮自己的目录即便 mtime 过期也不清理；名字带当前 run_token，但仍造在夹具根内。
    let current = artifact("sweep-current", run_token());
    make_dir(&current);
    let malformed = [
        root.join(format!("emrs-sweep-victim-{pid}")),
        root.join(format!("emrs-sweep-victim-{pid}-nothex")),
        root.join(format!("emrs--{pid}-{other}")),
        root.join("unrelated-old"),
    ];
    for path in &malformed {
        make_dir(path);
    }
    let file = artifact("sweep-file", other);
    std::fs::write(&file, b"not a directory").unwrap();
    let outside = temp_root.join(format!("emrs-sweep-outside-{pid}-{other}"));
    make_dir(&outside);

    for path in [&stale, &current, &file, &outside] {
        make_stale(path);
    }
    for path in &malformed {
        make_stale(path);
    }

    assert_eq!(
        sweep_stale_in(temp_root, MAX_AGE),
        1,
        "只清理一个过期合法目录"
    );
    assert!(!stale.exists(), "超过阈值的遗留目录应被清理");
    assert!(fresh.exists(), "未到阈值的目录不应被清理");
    assert!(current.exists(), "本轮运行的目录永远不清理");
    assert!(file.exists(), "形似产物命名的文件不能清理");
    assert!(outside.exists(), "专属目录外的同名旧目录不能清理");
    for path in &malformed {
        assert!(path.exists(), "不应清理：{}", path.display());
    }
}

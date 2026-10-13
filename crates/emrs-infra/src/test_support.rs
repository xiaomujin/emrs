//! 集成测试共用工具：测试临时库目录命名与历史遗留清理。
//!
//! 只服务 `tests/`（生产路径不引用）。放在 emrs-infra 是因为三个 crate 的集成测试
//! 都依赖 infra，可以共用同一份临时目录规则，避免各文件各写一遍 `format!`。

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 历史遗留目录的保留时长：超过它的 `%TEMP%/emrs-*` 会在首次取目录时被清掉。
/// 取 1 小时——正常测试套件跑不了这么久，不会误删别的进程正在用的目录。
const STALE_AFTER: Duration = Duration::from_secs(3600);

/// 本轮进程运行的唯一标记，进程内恒定。
///
/// 临时目录名必须带它：Windows 上 pid 会被复用，若目录名只由 pid 决定，
/// 上一轮运行遗留的同名目录会被 `?mode=rwc` 当成旧库打开 → UNIQUE 约束冲突
/// → 整条套件偶发失败。
pub fn run_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{nanos:x}")
    })
}

/// 测试用临时目录：`%TEMP%/emrs-{prefix}-{pid}-{run_token}`。
///
/// 同一进程内同 `prefix` 恒定（多个阶段要复用同一个库），跨进程运行唯一。
/// 首次调用时顺带清理历史遗留目录，见 [`sweep_stale`]。
pub fn temp_dir(prefix: &str) -> PathBuf {
    static SWEPT: OnceLock<()> = OnceLock::new();
    SWEPT.get_or_init(|| {
        sweep_stale(STALE_AFTER);
    });
    std::env::temp_dir().join(format!(
        "emrs-{prefix}-{}-{}",
        std::process::id(),
        run_token()
    ))
}

/// 清理 `%TEMP%` 下 mtime 早于 `max_age` 的 `emrs-*` 目录，返回清理个数。
///
/// 跳过名字里带本轮 [`run_token`] 的目录（本轮正在用）；任何 IO 失败静默跳过
/// ——测试工具不该因为清理失败而让套件挂掉。
pub fn sweep_stale(max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return 0;
    };
    let token = run_token();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("emrs-") || name.contains(token) {
            continue;
        }
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= max_age);
        if old_enough && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

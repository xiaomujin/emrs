//! 集成测试共用工具：测试临时库目录命名与历史遗留清理。
//!
//! 只服务 `tests/`（生产路径不引用）。放在 emrs-infra 是因为三个 crate 的集成测试
//! 都依赖 infra，可以共用同一份临时目录规则，避免各文件各写一遍 `format!`。
//!
//! 测试产物统一落在系统临时根下的专属子目录 `emrs-test-artifacts-v1`；清扫只读取
//! 该目录内符合命名约定的旧目录，不扫描临时根里的其他内容。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 测试产物专属子目录名，位于系统临时根之下。
const ARTIFACT_DIR_NAME: &str = "emrs-test-artifacts-v1";

/// 历史遗留目录的保留时长：超过它的本模块测试目录会在首次取目录时被清掉。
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

/// 测试用临时目录：`%TEMP%/emrs-test-artifacts-v1/emrs-{prefix}-{pid}-{run_token}`。
///
/// 同一进程内同 `prefix` 恒定（多个阶段要复用同一个库），跨进程运行唯一。
/// 首次调用时顺带清理历史遗留目录，见 [`sweep_stale`]。
pub fn temp_dir(prefix: &str) -> PathBuf {
    static SWEPT: OnceLock<()> = OnceLock::new();
    SWEPT.get_or_init(|| {
        sweep_stale(STALE_AFTER);
    });
    std::env::temp_dir().join(ARTIFACT_DIR_NAME).join(format!(
        "emrs-{prefix}-{}-{}",
        std::process::id(),
        run_token()
    ))
}

/// 判断名字是否严格符合 `emrs-{prefix}-{pid}-{run_token}`：prefix 非空且仅含 ASCII
/// 字母数字、`-`、`_`；pid 为规范十进制数字；run_token 为非空小写十六进制串。
fn is_artifact_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("emrs-") else {
        return false;
    };
    let mut parts = rest.rsplitn(3, '-');
    let (Some(token), Some(pid), Some(prefix)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let valid_prefix = !prefix.is_empty()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let valid_pid = !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && pid.parse::<u32>().is_ok_and(|p| p.to_string() == pid);
    let valid_token = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid_prefix && valid_pid && valid_token
}

/// 清扫指定临时根下专属产物目录中的历史遗留目录，返回清理个数。
///
/// 只读取 `<temp_root>/emrs-test-artifacts-v1` 的直接子项，且专属根必须是真实目录
/// （不跟随符号链接）。只删除名字符合 `emrs-{prefix}-{pid}-{run_token}`、确为目录、
/// mtime 早于 `max_age` 且不带本轮 [`run_token`] 的条目；普通文件以及专属目录之外的
/// 任何内容都不碰。任何 IO 失败静默跳过——测试工具不该因为清理失败而让套件挂掉。
pub fn sweep_stale_in(temp_root: &Path, max_age: Duration) -> usize {
    let root = temp_root.join(ARTIFACT_DIR_NAME);
    let Ok(meta) = std::fs::symlink_metadata(&root) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let token = run_token();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_artifact_dir_name(name) || name.rsplit_once('-').is_some_and(|(_, t)| t == token) {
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

/// 清理当前进程临时根下专属产物目录中的历史遗留目录，返回清理个数。
///
/// 不会清扫系统临时根里的 `emrs-*` 或其他共享内容；规则见 [`sweep_stale_in`]。
pub fn sweep_stale(max_age: Duration) -> usize {
    sweep_stale_in(&std::env::temp_dir(), max_age)
}

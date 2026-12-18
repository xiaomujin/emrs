//! 本地媒体路径解释：把旧 `file://` 身份与 Windows verbatim 路径还原成可打开的本地路径。
//!
//! 数据库仍保留扫描时写入的 `path_url`（本地 STRM 相对路径为旧 `file://...` 字符串），
//! 播放、自动探测、手动探测与清理统一经 [`local_file_path`] 解释，不把存储值改成另一套身份。

use std::borrow::Cow;

/// 取 `file://` 后的路径；scheme 大小写不敏感。非 `file://` 返回值不用。
fn strip_file_scheme(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    (bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"file://")).then(|| &value[7..])
}

/// 剥掉 Windows verbatim 前缀，返回 `(剩余路径, 是否 UNC)`。
///
/// 支持 `\\?\D:\`、`//?/D:/`、`\\?\UNC\`、`//?/UNC/`。
fn strip_verbatim(value: &str) -> Option<(&str, bool)> {
    let bytes = value.as_bytes();
    if bytes.len() < 4 || !(&bytes[..4] == b"\\\\?\\" || &bytes[..4] == b"//?/") {
        return None;
    }
    let rest = &value[4..];
    let rest_bytes = rest.as_bytes();
    if rest_bytes.len() >= 4
        && rest_bytes[..3].eq_ignore_ascii_case(b"UNC")
        && matches!(rest_bytes[3], b'\\' | b'/')
    {
        return Some((&rest[4..], true));
    }
    Some((rest, false))
}

/// 是否 Windows 盘符开头（`X:`，不要求后跟分隔符）。
fn starts_with_drive(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Windows 路径分隔符统一为正斜杠；无变化时借用原串。
fn forward_slashes(value: &str) -> Cow<'_, str> {
    if value.contains('\\') {
        Cow::Owned(value.replace('\\', "/"))
    } else {
        Cow::Borrowed(value)
    }
}

/// 把媒体路径解释为本地文件系统路径。
///
/// - 远端 URL、Unix 绝对路径、普通相对路径与普通字符串原样借用返回，不改写身份；
/// - 旧 `file://`：去掉 scheme，支持 `file:///D:/...`、旧 `file://D:/...`、
///   Unix `file:///home/...`、UNC `file://server/share/...` 与
///   `file:////server/share/...`；
/// - Windows verbatim（`\\?\`、`//?/`、`\\?\UNC\`、`//?/UNC/`，含 `file://` 后接的形式，
///   例如扫描器从 verbatim 根生成的 `file:////?/D:/...`）剥掉前缀、统一为正斜杠；
/// - 相对路径中的 `..` 保留给文件系统解析（剥掉 verbatim 后 Windows 才会正确解析它），
///   不做真实 IO / canonicalize。
///
/// 返回值无变化时是 `Cow::Borrowed`，需要改写时才分配。
pub fn local_file_path(value: &str) -> Cow<'_, str> {
    let rest = match strip_file_scheme(value) {
        Some(rest) => rest,
        None => {
            // 没有 file:// 的普通路径/字符串保持不变；Windows verbatim 路径也允许直接传入。
            if strip_verbatim(value).is_none() {
                return Cow::Borrowed(value);
            }
            value
        }
    };

    // 1) Windows verbatim 前缀：`\\?\D:\...` / `//?/D:/...` / `...UNC...`。
    if let Some((inner, is_unc)) = strip_verbatim(rest) {
        if is_unc {
            return Cow::Owned(format!("//{}", inner.replace('\\', "/")));
        }
        return forward_slashes(inner);
    }

    // 2) file:// 的 authority 为 localhost：去掉它，留下绝对路径部分。
    let rest = if rest.len() > 9
        && rest.as_bytes()[..9].eq_ignore_ascii_case(b"localhost")
        && rest.as_bytes()[9] == b'/'
    {
        &rest[9..]
    } else {
        rest
    };
    if rest.is_empty() {
        return Cow::Borrowed(rest);
    }

    // 3) `file:///D:/...`：去掉盘符前的额外 `/`，得到普通 Windows 盘符路径。
    if let Some(path) = rest.strip_prefix('/') {
        if starts_with_drive(path) {
            return forward_slashes(path);
        }
        // `file:////server/share/...`（UNC）与 `file:///home/...`（Unix）都以 `/` 开头。
        // 只有 UNC 反斜杠混用时才需要归一；普通 Unix 路径保留原字符。
        if rest.starts_with("//") {
            return forward_slashes(rest);
        }
        return Cow::Borrowed(rest);
    }

    // 4) 旧 `file://D:/...`：scanner 旧输出直接在 scheme 后接盘符。
    if starts_with_drive(rest) {
        return forward_slashes(rest);
    }

    // 5) `file://\\server\share`：反斜杠写法的 UNC。
    if let Some(unc) = rest.strip_prefix(r"\\") {
        return Cow::Owned(format!("//{}", unc.replace('\\', "/")));
    }

    // 6) `file://server/share/...`：file URL 的 authority 即 UNC 主机。
    Cow::Owned(format!("//{}", rest.replace('\\', "/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 远端 URL、Unix 路径、普通盘符路径与普通字符串原样借用返回。
    #[test]
    fn leaves_remote_urls_and_plain_paths_unchanged() {
        for value in [
            "https://cdn.example.com/a.mp4",
            "http://cdn.example.com/a.mp4",
            "/media/tree/ep01.mkv",
            "relative/path.mkv",
            "D:/media/movie.mp4",
            r"D:\media\movie.mp4",
            r"\\server\share\movie.mp4",
            "//server/share/movie.mp4",
            "not a path",
        ] {
            assert_eq!(local_file_path(value), value, "{value} 应原样保留");
            assert!(
                matches!(local_file_path(value), Cow::Borrowed(_)),
                "{value} 应零分配借用"
            );
        }
    }

    /// 旧 Windows `file://`（`file:///D:/`、`file://D:/`、反斜杠盘符）还原为普通盘符路径。
    #[test]
    fn strips_legacy_file_url_for_windows_drive() {
        assert_eq!(local_file_path("file:///D:/media/x.mp4"), "D:/media/x.mp4");
        assert_eq!(local_file_path("file://D:/media/x.mp4"), "D:/media/x.mp4");
        assert_eq!(local_file_path("file://D:\\media\\x.mp4"), "D:/media/x.mp4");
        assert_eq!(local_file_path("FILE:///D:/media/x.mp4"), "D:/media/x.mp4");
    }

    /// Windows verbatim 前缀剥离为正斜杠路径，`..` 段保留给文件系统解析。
    #[test]
    fn strips_verbatim_prefix_and_keeps_dotdot_for_os_resolution() {
        assert_eq!(
            local_file_path("file:////?/D:/lib/LibStrm/Movies/../payload.bin"),
            "D:/lib/LibStrm/Movies/../payload.bin"
        );
        assert_eq!(
            local_file_path(r"\\?\D:\lib\Movies\..\payload.bin"),
            "D:/lib/Movies/../payload.bin"
        );
        assert_eq!(
            local_file_path("//?/D:/lib/Movies/../payload.bin"),
            "D:/lib/Movies/../payload.bin"
        );
    }

    /// UNC 的 `file://server/share`、`file:////server/share`、verbatim UNC 均还原为 `//server/share`。
    #[test]
    fn handles_unc_and_verbatim_unc() {
        assert_eq!(
            local_file_path("file:////?/UNC/server/share/movie.mp4"),
            "//server/share/movie.mp4"
        );
        assert_eq!(
            local_file_path(r"\\?\UNC\server\share\movie.mp4"),
            "//server/share/movie.mp4"
        );
        assert_eq!(
            local_file_path("file://server/share/movie.mp4"),
            "//server/share/movie.mp4"
        );
        assert_eq!(
            local_file_path("file:////server/share/movie.mp4"),
            "//server/share/movie.mp4"
        );
        assert_eq!(
            local_file_path(r"file://\\server\share\movie.mp4"),
            "//server/share/movie.mp4"
        );
    }

    /// Unix `file:///home/...` 与 `file://localhost/...` 还原为 Unix 绝对路径。
    #[test]
    fn preserves_unix_file_url_and_localhost() {
        assert_eq!(
            local_file_path("file:///home/user/Movies/../movie.mp4"),
            "/home/user/Movies/../movie.mp4"
        );
        assert_eq!(
            local_file_path("file://localhost/home/user/movie.mp4"),
            "/home/user/movie.mp4"
        );
        assert_eq!(
            local_file_path("file://localhost/D:/movie.mp4"),
            "D:/movie.mp4"
        );
    }
}

//! URL 与诊断文本脱敏由共享 diagnostics crate 提供；本模块保留 RTSP 请求拆分。

pub use diagnostics::{redact_diagnostic_text, redact_rtsp_urls, sanitize_rtsp_url};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_credentials_and_query() {
        assert_eq!(
            sanitize_rtsp_url("rtsp://admin:pw@192.0.2.10:8554/live?session=xyz&k=1"),
            "rtsp://192.0.2.10:8554/live"
        );
    }

    #[test]
    fn keeps_plain_url() {
        assert_eq!(
            sanitize_rtsp_url("rtsp://cam.local:554/stream"),
            "rtsp://cam.local:554/stream"
        );
    }

    #[test]
    fn handles_no_path_and_empty_host() {
        assert_eq!(
            sanitize_rtsp_url("rtsp://1.2.3.4:554"),
            "rtsp://1.2.3.4:554"
        );
        assert_eq!(sanitize_rtsp_url("rtsp://"), "<RTSP 地址无效>");
        assert_eq!(sanitize_rtsp_url("rtsp://user:pw@"), "<RTSP 地址无效>");
    }

    #[test]
    fn non_rtsp_input_is_masked() {
        assert_eq!(sanitize_rtsp_url("http://a.b/c"), "<非RTSP URL>");
    }

    #[test]
    fn redacts_all_urls_in_text() {
        let raw = "connect to rtsp://u:p@h:554/a?x=1 failed, retry rtsp://q:w@i/j?z=2 now";
        let out = redact_rtsp_urls(raw);
        assert!(!out.contains(":p@") && !out.contains("x=1") && !out.contains("q:w"));
        assert!(out.contains("rtsp://h:554/a"));
        assert!(out.contains("rtsp://i/j"));
        // 非上下文部分保留
        assert!(out.starts_with("connect to "));
        assert!(out.ends_with(" now"));
    }

    #[test]
    fn redact_leaves_text_without_urls() {
        assert_eq!(redact_rtsp_urls("普通错误消息"), "普通错误消息");
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn sanitizes_query_without_path() {
        assert_eq!(
            sanitize_rtsp_url("rtsp://user:pw@example.com?token=secret"),
            "rtsp://example.com"
        );
    }

    #[test]
    fn redacts_absolute_paths_and_urls() {
        let raw = r"Failed to delete 'C:\Users\name\AppData\Local\Temp\zapit-hls\0123456789abcdef0123456789abcdef\seg00000.ts'; rtsp://u:p@cam/x?token=secret";
        let out = redact_diagnostic_text(raw);
        assert!(!out.contains("name"));
        assert!(!out.contains("0123456789abcdef"));
        assert!(!out.contains("u:p"));
        assert!(!out.contains("token=secret"));
        assert!(out.contains("<path>"));
    }

    #[test]
    fn redacts_file_urls_and_quoted_paths_with_spaces() {
        let raw = concat!(
            "open 'file:///C:/Users/test user/session token/file.ts' and ",
            "\"C:/Users/another user/private file.ts\" and '/tmp/other user/file.ts'"
        );
        let out = redact_diagnostic_text(raw);
        for secret in [
            "test user",
            "session token",
            "another user",
            "other user",
            "file:///",
        ] {
            assert!(!out.contains(secret), "脱敏残留 {secret}: {out}");
        }
        assert_eq!(redact_diagnostic_text(&out), out);
    }

    #[test]
    fn redacts_unix_container_paths() {
        for path in [
            "/root/session/file.ts",
            "/srv/zapit/session/file.ts",
            "/mnt/data/session/file.ts",
            "/data/session/file.ts",
            "/opt/zapit/session/file.ts",
            "/usr/local/session/file.ts",
        ] {
            let out = redact_diagnostic_text(path);
            assert_eq!(out, "<path>", "未脱敏: {path}");
        }
    }
}

/// rtsp:// URL 的组成部分（用于 rtspsrc SETUP URL 重写兼容）。
#[derive(Clone, PartialEq)]
pub struct RtspUrlParts {
    /// 绝对路径（不含 query），如 `/live/test`。
    pub abspath: String,
    /// 目录前缀（含末尾 `/`），如 `/live/`；无路径段时为 `/`。
    pub dir: String,
    /// 查询串（不含 `?`）；无 query 时为空。
    pub query: String,
}

impl std::fmt::Debug for RtspUrlParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspUrlParts")
            .field("abspath", &self.abspath)
            .field("dir", &self.dir)
            .field("query", &"<redacted>")
            .finish()
    }
}

/// 拆分 rtsp:// URL 的 path/query（仅支持标准 rtsp://host[:port]/path[?query]）。
/// token 型服务（访问令牌放在 URL 查询串里）的 query 必须在 SETUP 请求中保留。
pub fn split_rtsp_url_parts(url: &str) -> Option<RtspUrlParts> {
    let rest = url.strip_prefix("rtsp://")?;
    // 去掉 userinfo 后再拆 path
    let after_host = match rest.split_once('/') {
        Some((_authority, p)) => p,
        None => {
            return Some(RtspUrlParts {
                abspath: "/".into(),
                dir: "/".into(),
                query: String::new(),
            });
        }
    };
    let (path, query) = match after_host.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (after_host, String::new()),
    };
    let abspath = format!("/{path}");
    let dir = match abspath.rsplit_once('/') {
        Some((d, _)) if !d.is_empty() => format!("{d}/"),
        _ => "/".to_string(),
    };
    Some(RtspUrlParts {
        abspath,
        dir,
        query,
    })
}

#[cfg(test)]
mod url_parts_tests {
    use super::*;

    #[test]
    fn splits_path_and_query() {
        let p = split_rtsp_url_parts("rtsp://cam.example/live/test?token=abc").expect("可解析");
        assert_eq!(p.abspath, "/live/test");
        assert_eq!(p.dir, "/live/");
        assert_eq!(p.query, "token=abc");
    }

    #[test]
    fn handles_userinfo_and_no_query() {
        let p = split_rtsp_url_parts("rtsp://u:p@h:554/stream").expect("可解析");
        assert_eq!(p.abspath, "/stream");
        assert_eq!(p.dir, "/");
        assert_eq!(p.query, "");
    }

    #[test]
    fn debug_redacts_query() {
        let parts = split_rtsp_url_parts("rtsp://cam.example/live?token=secret").unwrap();
        let debug = format!("{parts:?}");
        assert!(!debug.contains("token=secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn rejects_non_rtsp() {
        assert!(split_rtsp_url_parts("http://a.b/c").is_none());
    }
}

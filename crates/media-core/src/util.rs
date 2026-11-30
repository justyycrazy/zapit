//! URL 脱敏工具（PLAN.md §11）。
//!
//! RTSP URL 可能含账号、签名或临时授权参数：
//! - 内存中保留原始 URL（服务器要求的形态）；
//! - 任何展示/日志/错误文本仅允许出现脱敏摘要。

/// 脱敏单个 rtsp:// URL：去除 userinfo 与查询参数，保留 host:port/path。
///
/// 例：`rtsp://admin:secret@1.2.3.4:554/cam?token=x` → `rtsp://1.2.3.4:554/cam`
pub fn sanitize_rtsp_url(url: &str) -> String {
    let Some(rest) = url.strip_prefix("rtsp://") else {
        return "<非RTSP URL>".to_string();
    };
    // 拆 host 段与 path 段
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    // 去除 userinfo（最后一个 '@' 之前的部分）
    let host = match authority.rsplit_once('@') {
        Some((_userinfo, h)) => h,
        None => authority,
    };
    if host.is_empty() {
        return "<RTSP 地址无效>".to_string();
    }
    // 去除查询参数
    let path = path.map(|p| match p.split_once('?') {
        Some((clean, _query)) => clean,
        None => p,
    });
    match path {
        Some(p) if !p.is_empty() => format!("rtsp://{host}/{p}"),
        Some(_) => format!("rtsp://{host}"),
        None => format!("rtsp://{host}"),
    }
}

/// 把任意文本中出现的所有 rtsp:// URL 替换为脱敏摘要
/// （用于错误消息、GStreamer 调试文本等可能的 location 泄漏面）。
pub fn redact_rtsp_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("rtsp://") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        // URL 边界：空白、引号、括号、逗号（覆盖常见错误文本上下文）
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ',' | ';'))
            .unwrap_or(after.len());
        out.push_str(&sanitize_rtsp_url(&after[..end]));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_credentials_and_query() {
        assert_eq!(
            sanitize_rtsp_url("rtsp://admin:pw@10.0.0.5:8554/live?session=xyz&k=1"),
            "rtsp://10.0.0.5:8554/live"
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
        assert_eq!(sanitize_rtsp_url("rtsp://1.2.3.4:554"), "rtsp://1.2.3.4:554");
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

/// rtsp:// URL 的组成部分（用于 rtspsrc SETUP URL 重写兼容）。
#[derive(Debug, Clone, PartialEq)]
pub struct RtspUrlParts {
    /// 绝对路径（不含 query），如 `/live/test`。
    pub abspath: String,
    /// 目录前缀（含末尾 `/`），如 `/live/`；无路径段时为 `/`。
    pub dir: String,
    /// 查询串（不含 `?`）；无 query 时为空。
    pub query: String,
}

/// 拆分 rtsp:// URL 的 path/query（仅支持标准 rtsp://host[:port]/path[?query]）。
/// token 型服务（如 rtsp.rtsplink.com）的 query 必须在 SETUP 请求中保留。
pub fn split_rtsp_url_parts(url: &str) -> Option<RtspUrlParts> {
    let rest = url.strip_prefix("rtsp://")?;
    // 去掉 userinfo 后再拆 path
    let after_host = match rest.split_once('/') {
        Some((_authority, p)) => p,
        None => return Some(RtspUrlParts {
            abspath: "/".into(),
            dir: "/".into(),
            query: String::new(),
        }),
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
    Some(RtspUrlParts { abspath, dir, query })
}

#[cfg(test)]
mod url_parts_tests {
    use super::*;

    #[test]
    fn splits_path_and_query() {
        let p = split_rtsp_url_parts("rtsp://rtsp.rtsplink.com/live/test?token=abc").expect("可解析");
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
    fn rejects_non_rtsp() {
        assert!(split_rtsp_url_parts("http://a.b/c").is_none());
    }
}

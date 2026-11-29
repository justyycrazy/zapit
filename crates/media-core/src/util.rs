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

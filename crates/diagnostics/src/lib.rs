use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

pub struct RedactingWriter<W: std::io::Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: std::io::Write> RedactingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn flush_pending(&mut self) -> std::io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        let text = String::from_utf8_lossy(&pending);
        self.inner
            .write_all(redact_diagnostic_text(&text).as_bytes())
    }
}

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let text = String::from_utf8_lossy(&line);
            self.inner
                .write_all(redact_diagnostic_text(&text).as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_pending()?;
        self.inner.flush()
    }
}

impl<W: std::io::Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush_pending();
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

pub fn init_from_env() -> bool {
    let enabled = std::env::var("ZAPIT_DIAGNOSTICS").as_deref() == Ok("1");
    set_enabled(enabled);
    enabled
}

#[doc(hidden)]
pub fn emit(level: tracing::Level, target: &'static str, message: String) {
    let message = redact_diagnostic_text(&message);
    match level {
        tracing::Level::ERROR => {
            tracing::error!(target: "zapit::diagnostics", "[{target}] {message}")
        }
        tracing::Level::WARN => {
            tracing::warn!(target: "zapit::diagnostics", "[{target}] {message}")
        }
        tracing::Level::INFO => {
            tracing::info!(target: "zapit::diagnostics", "[{target}] {message}")
        }
        tracing::Level::DEBUG => {
            tracing::debug!(target: "zapit::diagnostics", "[{target}] {message}")
        }
        tracing::Level::TRACE => {
            tracing::trace!(target: "zapit::diagnostics", "[{target}] {message}")
        }
    }
}

#[macro_export]
macro_rules! diag_error {
    ($($arg:tt)*) => {{
        if $crate::enabled() {
            $crate::emit(tracing::Level::ERROR, module_path!(), format!($($arg)*));
        }
    }};
}

#[macro_export]
macro_rules! diag_warn {
    ($($arg:tt)*) => {{
        if $crate::enabled() {
            $crate::emit(tracing::Level::WARN, module_path!(), format!($($arg)*));
        }
    }};
}

#[macro_export]
macro_rules! diag_info {
    ($($arg:tt)*) => {{
        if $crate::enabled() {
            $crate::emit(tracing::Level::INFO, module_path!(), format!($($arg)*));
        }
    }};
}

#[macro_export]
macro_rules! diag_debug {
    ($($arg:tt)*) => {{
        if $crate::enabled() {
            $crate::emit(tracing::Level::DEBUG, module_path!(), format!($($arg)*));
        }
    }};
}

pub fn sanitize_rtsp_url(url: &str) -> String {
    if !url
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("rtsp://"))
    {
        return "<非RTSP URL>".to_string();
    }
    let rest = &url[7..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.is_empty() {
        return "<RTSP 地址无效>".to_string();
    }
    let path = suffix
        .strip_prefix('/')
        .map(|path| path.split(['?', '#']).next().unwrap_or(""));
    match path {
        Some(p) if !p.is_empty() => format!("rtsp://{host}/{p}"),
        _ => format!("rtsp://{host}"),
    }
}

pub fn redact_rtsp_urls(text: &str) -> String {
    redact_urls(text, true)
}

pub fn redact_diagnostic_text(text: &str) -> String {
    let text = redact_urls(text, false);
    let text = redact_sensitive_fields(&text);
    let text = redact_session_tokens(&text);
    redact_paths(&text)
}

fn find_scheme(text: &str, rtsp_only: bool) -> Option<(usize, &'static str)> {
    let lower = text.to_ascii_lowercase();
    for (index, _) in text.char_indices() {
        if lower[index..].starts_with("rtsp://") {
            return Some((index, "rtsp://"));
        }
        if !rtsp_only {
            for scheme in ["https://", "http://", "rtp://", "file://"] {
                if lower[index..].starts_with(scheme) {
                    return Some((index, scheme));
                }
            }
        }
    }
    None
}

fn value_end(text: &str, start: usize) -> usize {
    let rest = &text[start..];
    let quote = text[..start]
        .chars()
        .next_back()
        .and_then(|c| matches!(c, '\'' | '"').then_some(c));
    if let Some(quote) = quote {
        return rest
            .char_indices()
            .find_map(|(i, c)| (c == quote).then_some(start + i))
            .unwrap_or(text.len());
    }
    rest.char_indices()
        .find_map(|(i, c)| {
            (c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']' | '}' | '<' | '>' | ',' | ';'))
                .then_some(start + i)
        })
        .unwrap_or(text.len())
}

fn redact_urls(text: &str, rtsp_only: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, scheme)) = find_scheme(rest, rtsp_only) {
        out.push_str(&rest[..start]);
        let end = value_end(rest, start);
        let url = &rest[start..end];
        match scheme {
            "rtsp://" => out.push_str(&sanitize_rtsp_url(url)),
            "file://" => out.push_str("<path>"),
            _ => out.push_str("<url>"),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn redact_sensitive_fields(text: &str) -> String {
    const KEYS: [&str; 9] = [
        "authorization",
        "access_token",
        "password",
        "user-pw",
        "user_id",
        "user-id",
        "passwd",
        "token",
        "username",
    ];
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let found = KEYS
            .iter()
            .filter_map(|key| {
                lower[index..].find(key).and_then(|offset| {
                    let start = index + offset;
                    let before_ok = text[..start]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'));
                    let after = start + key.len();
                    let mut suffix = text[after..].trim_start();
                    let separator_len = suffix
                        .chars()
                        .next()
                        .filter(|c| matches!(c, ':' | '='))?
                        .len_utf8();
                    suffix = &suffix[separator_len..];
                    let value_start = text.len() - suffix.len();
                    before_ok.then_some((start, after, value_start, *key))
                })
            })
            .min_by_key(|(start, _, _, _)| *start);
        let Some((_start, after, value_start, key)) = found else {
            out.push_str(&text[index..]);
            break;
        };
        out.push_str(&text[index..value_start]);
        let value_start = after.max(value_start);
        let value_start =
            value_start + text[value_start..].len() - text[value_start..].trim_start().len();
        let end = if key == "authorization" {
            text[value_start..]
                .find(['\r', '\n'])
                .map(|offset| value_start + offset)
                .unwrap_or(text.len())
        } else {
            value_end(text, value_start)
        };
        out.push_str("<redacted>");
        index = end;
    }
    out
}

fn redact_session_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let ch = rest.chars().next().expect("非空字符串");
        let is_token = rest
            .get(..32)
            .is_some_and(|candidate| candidate.bytes().all(|b| b.is_ascii_hexdigit()))
            && text[..index]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric())
            && rest[32..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if is_token {
            out.push_str("<token>");
            index += 32;
        } else {
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

fn redact_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let bytes = rest.as_bytes();
        let at_path_boundary = text[..index]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '/' | '\\'));
        let windows_drive = at_path_boundary
            && bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        let windows_unc = at_path_boundary && rest.starts_with(r"\\");
        let unix_absolute = at_path_boundary
            && [
                "/home/",
                "/root/",
                "/tmp/",
                "/var/",
                "/srv/",
                "/mnt/",
                "/media/",
                "/data/",
                "/opt/",
                "/usr/",
                "/etc/",
                "/Users/",
                "/private/",
            ]
            .iter()
            .any(|prefix| rest.starts_with(prefix));
        let file_url = at_path_boundary && rest.starts_with("file://");
        if windows_drive || windows_unc || unix_absolute || file_url {
            let end = value_end(text, index);
            out.push_str("<path>");
            index = end;
            continue;
        }
        let ch = rest.chars().next().expect("非空字符串");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_rtsp_credentials_query_and_fragment() {
        assert_eq!(
            sanitize_rtsp_url("RTSP://admin:pw@192.0.2.10:8554/live?token=x#secret"),
            "rtsp://192.0.2.10:8554/live"
        );
        assert_eq!(sanitize_rtsp_url("http://example.com"), "<非RTSP URL>");
        assert_eq!(sanitize_rtsp_url("rtsp://user:pw@"), "<RTSP 地址无效>");
    }

    #[test]
    fn redacts_all_url_kinds_and_session_tokens() {
        let token = "0123456789abcdef0123456789abcdef";
        let raw = format!(
            "rtsp://u:p@cam:554/live?token=secret http://127.0.0.1:9000/{token}/index.m3u8 https://user:pw@example.test/x?key=value rtp://239.1.2.3:5004"
        );
        let out = redact_diagnostic_text(&raw);
        for secret in [
            "u:p",
            "token=secret",
            token,
            "user:pw",
            "key=value",
            "239.1.2.3",
        ] {
            assert!(!out.contains(secret), "脱敏残留 {secret}: {out}");
        }
        assert!(out.contains("rtsp://cam:554/live"));
        assert_eq!(out.matches("<url>").count(), 3);
    }

    #[test]
    fn redacts_sensitive_fields_and_authorization() {
        let raw = "Authorization: Basic dXNlcjpwYXNz\nuser-id=private user-pw: secret password=another token=abc";
        let out = redact_diagnostic_text(raw);
        for secret in ["dXNlcjpwYXNz", "private", "secret", "another", "abc"] {
            assert!(!out.contains(secret), "脱敏残留 {secret}: {out}");
        }
        assert!(!out.to_ascii_lowercase().contains("basic"));
    }

    #[test]
    fn redacts_private_paths_and_quoted_urls_with_spaces() {
        let raw = concat!(
            "open 'file:///C:/Users/test user/session token/file.ts' and ",
            "\"C:/Users/another user/private file.ts\" and '/tmp/other user/file.ts' and ",
            "\\\\server\\private\\file.ts and /Users/name/private/file.ts"
        );
        let out = redact_diagnostic_text(raw);
        for secret in [
            "test user",
            "session token",
            "another user",
            "other user",
            "private\\file.ts",
            "/Users/name",
        ] {
            assert!(!out.contains(secret), "脱敏残留 {secret}: {out}");
        }
        assert!(out.contains("<path>"));
    }

    #[test]
    fn redacts_non_ascii_and_fields_in_input_order() {
        let raw = "中文🔐 password=first 其他 Authorization: Bearer second 中文";
        let out = redact_diagnostic_text(raw);
        for secret in ["first", "second"] {
            assert!(!out.contains(secret), "脱敏残留 {secret}: {out}");
        }
        assert!(out.contains("中文🔐"));
        assert!(out.contains("其他"));
    }

    #[test]
    fn writer_redacts_across_write_boundaries() {
        use std::io::Write as _;

        let mut output = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut output);
            writer.write_all(b"prefix http://user:pass@exa").unwrap();
            writer.write_all(b"mple.test/x?token=secret\n").unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        for secret in ["user", "pass", "example.test", "secret"] {
            assert!(!text.contains(secret), "输出残留 {secret}: {text}");
        }
        assert!(text.contains("<url>"));
    }

    #[test]
    fn redaction_is_idempotent() {
        let raw = "http://u:p@host/x?token=secret C:\\Users\\name\\x.ts Authorization: Bearer abc";
        let once = redact_diagnostic_text(raw);
        assert_eq!(redact_diagnostic_text(&once), once);
    }
}

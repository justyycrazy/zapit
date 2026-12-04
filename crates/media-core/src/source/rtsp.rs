//! RTSP 连接器：rtspsrc 会话管理、Transport、错误分类。
//!
//! 会话协商由管线内的 rtspsrc 完成（见 pipeline.rs PipelineSource::Rtsp）；
//! 本模块职责：
//! - RTSP 总线错误文本 → 结构化错误分类（连接/认证/会话/SDP/传输/超时）；
//! - 分类文本一律先脱敏（rtspsrc 调试信息可能含完整 location）。

use crate::error::ProductionError;
use crate::util::redact_rtsp_urls;

/// 把 rtspsrc/管线错误文本分类为结构化 RTSP 错误。
///
/// `streams_established`：音视频流是否已建立——同一 "timeout" 文本
/// 在流建立前是“PLAY 成功但无 RTP 数据”，建立后是“Session 超时/断流”。
pub(crate) fn classify_rtsp_error_details(
    msg: &str,
    domain: Option<&str>,
    code: Option<i32>,
    streams_established: bool,
    media_timeout: std::time::Duration,
) -> ProductionError {
    let raw = msg.to_string();
    let m = raw.to_lowercase();
    let redacted = || redact_rtsp_urls(&raw);
    // 原始错误文本（已脱敏）只进日志；返回给上层的载荷为用户可读摘要
    diagnostics::diag_error!(
        "RTSP 错误分类: {} (domain={domain:?}, code={code:?})",
        redacted()
    );

    if domain.is_some_and(|domain| domain.contains("rtsp")) {
        match code {
            Some(401 | 403) => return ProductionError::AuthFailed("请检查用户名和密码".into()),
            Some(461) => {
                return ProductionError::TransportNegotiationFailed(
                    "请尝试更换传输方式（TCP/UDP）".into(),
                );
            }
            Some(404 | 454 | 455 | 503) => {
                return ProductionError::RtspSession("流地址或路径可能无效".into());
            }
            _ => {}
        }
    }
    if m.contains("401")
        || m.contains("unauthorized")
        || m.contains("authentication")
        || m.contains("not authorized")
        || m.contains("403")
        || m.contains("forbidden")
    {
        return ProductionError::AuthFailed("请检查用户名和密码".into());
    }
    if m.contains("461")
        || m.contains("unsupported transport")
        || (m.contains("no supported stream was found") && m.contains("transport protocols"))
    {
        return ProductionError::TransportNegotiationFailed("请尝试更换传输方式（TCP/UDP）".into());
    }
    if m.contains("could not connect")
        || m.contains("failed to connect")
        || m.contains("connection refused")
        || m.contains("connection reset")
        || m.contains("connection timed out")
        || m.contains("no route")
        || m.contains("name or service not known")
        || m.contains("resolve")
        || m.contains("cannot assign requested address")
    {
        return ProductionError::RtspConnect("请检查地址与网络".into());
    }
    if m.contains("sdp")
        && (m.contains("no ")
            || m.contains("not")
            || m.contains("fail")
            || m.contains("error")
            || m.contains("unsupported")
            || m.contains("could not"))
    {
        return ProductionError::SdpUnsupported("流格式不受支持".into());
    }
    if m.contains("timeout") || m.contains("timed out") {
        if streams_established {
            return ProductionError::RtspTimeout("服务器长时间无响应".into());
        }
        if m.contains("describe") || m.contains("setup") {
            return ProductionError::RtspSession("流地址或路径可能无效".into());
        }
        if m.contains("connect") {
            return ProductionError::RtspConnect("请检查地址与网络".into());
        }
        return ProductionError::PlayNoMedia(media_timeout.as_secs().max(1));
    }
    if m.contains("404")
        || m.contains("454")
        || m.contains("455")
        || m.contains("503")
        || m.contains("not found")
        || m.contains("describe")
        || m.contains("setup")
        || m.contains("play")
        || m.contains("rtsp session")
    {
        return ProductionError::RtspSession("流地址或路径可能无效".into());
    }
    ProductionError::RtspSession("流地址或路径可能无效".into())
}

#[cfg(test)]
fn classify_rtsp_error(msg: &str, streams_established: bool) -> ProductionError {
    classify_rtsp_error_details(
        msg,
        None,
        None,
        streams_established,
        std::time::Duration::from_secs(12),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_auth() {
        let e = classify_rtsp_error("Could not describe. (Code 401 Unauthorized)", false);
        assert!(matches!(e, ProductionError::AuthFailed(_)));
    }

    #[test]
    fn classifies_transport_461() {
        let e = classify_rtsp_error("Failed to SETUP: 461 Unsupported transport", false);
        assert!(matches!(e, ProductionError::TransportNegotiationFailed(_)));
    }

    #[test]
    fn classifies_no_supported_stream_as_transport() {
        let e = classify_rtsp_error(
            "No supported stream was found. You might need to allow more transport protocols",
            false,
        );
        assert!(matches!(e, ProductionError::TransportNegotiationFailed(_)));
    }

    #[test]
    fn classifies_connect_refused() {
        let e = classify_rtsp_error("Could not connect. Connection refused", false);
        assert!(matches!(e, ProductionError::RtspConnect(_)));
    }

    #[test]
    fn classifies_connection_timed_out_as_connect() {
        let e = classify_rtsp_error("connection timed out", false);
        assert!(matches!(e, ProductionError::RtspConnect(_)));
    }

    #[test]
    fn classifies_no_sdp() {
        let e = classify_rtsp_error("Could not get SDP from server", false);
        assert!(matches!(e, ProductionError::SdpUnsupported(_)));
    }

    #[test]
    fn classifies_timeout_before_streams_as_play_no_media() {
        let e = classify_rtsp_error("Timeout while waiting for data", false);
        assert!(matches!(e, ProductionError::PlayNoMedia(12)));
    }

    #[test]
    fn rtsp_domain_status_code_takes_precedence_over_text() {
        let e = classify_rtsp_error_details(
            "generic setup failure",
            Some("gst-rtsp-error-quark"),
            Some(461),
            false,
            std::time::Duration::from_secs(12),
        );
        assert!(matches!(e, ProductionError::TransportNegotiationFailed(_)));
    }

    #[test]
    fn negotiation_timeouts_are_not_play_no_media() {
        for message in [
            "Timeout while waiting for DESCRIBE response",
            "Timeout during SETUP negotiation",
        ] {
            let error = classify_rtsp_error(message, false);
            assert!(matches!(error, ProductionError::RtspSession(_)));
        }
    }

    #[test]
    fn classifies_timeout_after_streams_as_session_timeout() {
        let e = classify_rtsp_error("Timeout while waiting for data", true);
        assert!(matches!(e, ProductionError::RtspTimeout(_)));
    }

    #[test]
    fn classifies_session_failure() {
        let e = classify_rtsp_error("Could not PLAY. (Code 404 Not Found)", false);
        assert!(matches!(e, ProductionError::RtspSession(_)));
    }

    #[test]
    fn sanitizes_urls_in_messages() {
        let e = classify_rtsp_error(
            "could not connect to rtsp://admin:pw@cam:554/x?tok=1",
            false,
        );
        let text = e.to_string();
        assert!(!text.contains("admin:pw") && !text.contains("tok=1"));
    }
}

//! RTSP 连接器（阶段 3）：rtspsrc 会话管理、Transport、错误分类。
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
pub(crate) fn classify_rtsp_error(msg: &str, streams_established: bool) -> ProductionError {
    let raw = msg.to_string();
    let m = raw.to_lowercase();

    // 认证/授权（401/403 明确状态码优先）
    if m.contains("401") || m.contains("unauthorized") || m.contains("authentication")
        || m.contains("not authorized") || m.contains("403") || m.contains("forbidden")
    {
        return ProductionError::AuthFailed(redact_rtsp_urls(&raw));
    }
    // Transport 协商失败（461 Unsupported transport）
    if m.contains("461") || m.contains("unsupported transport") {
        return ProductionError::TransportNegotiationFailed(redact_rtsp_urls(&raw));
    }
    // 连接层失败（DNS/TCP），先于通用 timeout（"connection timed out" 归连接）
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
        return ProductionError::RtspConnect(redact_rtsp_urls(&raw));
    }
    // SDP 相关（不存在/不支持）
    if m.contains("sdp") && (m.contains("no ") || m.contains("not") || m.contains("fail")
        || m.contains("error") || m.contains("unsupported") || m.contains("could not"))
    {
        return ProductionError::SdpUnsupported(redact_rtsp_urls(&raw));
    }
    // DESCRIBE/SETUP/PLAY 会话层失败（404/454/455/503 等状态码或关键字）
    if m.contains("404") || m.contains("454") || m.contains("455") || m.contains("503")
        || m.contains("not found") || m.contains("describe") || m.contains("setup")
        || m.contains("play") || m.contains("rtsp session")
    {
        return ProductionError::RtspSession(redact_rtsp_urls(&raw));
    }
    // 超时类：按流是否已建立区分语义
    if m.contains("timeout") || m.contains("timed out") {
        return if streams_established {
            ProductionError::RtspTimeout(redact_rtsp_urls(&raw))
        } else {
            ProductionError::PlayNoMedia(0) // 秒数由调用方覆盖
        };
    }
    // 兜底：会话/运行错误
    ProductionError::RtspSession(redact_rtsp_urls(&raw))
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
        assert!(matches!(e, ProductionError::PlayNoMedia(_)));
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

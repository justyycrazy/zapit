//! media-core 错误分类。
//!
//! 错误可能携带 rtspsrc 调试文本（含 URL）：出站前一律经 `redacted()` 脱敏。

use thiserror::Error;

use crate::util::redact_diagnostic_text;

/// 生产核心错误：保留来源上下文，UI 层负责中文摘要与脱敏。
#[derive(Error, PartialEq, Clone)]
pub enum ProductionError {
    #[error("地址或配置非法: {0}")]
    InvalidConfig(String),

    #[error("网络接口或组播加入失败: {0}")]
    MulticastJoin(String),

    #[error("UDP 绑定失败: {0}")]
    UdpBind(String),

    #[error("RTP 接收超时（{0}s 内无数据）")]
    ReceiveTimeout(u64),

    #[error("RTP 结构不成立（{0} 个包内无有效 RTP 头）")]
    RtpStructureInvalid(u32),

    #[error("容器无法识别（{0} 个 RTP 包内无 MPEG-TS 结构）")]
    TsStructureInvalid(u32),

    #[error("缺少必要的流信息（等待音视频流超时）")]
    MissingStreams,

    #[error("不支持的容器: {0}")]
    UnsupportedContainer(String),

    #[error("不支持的视频编码: {0}")]
    UnsupportedVideoCodec(String),

    #[error("不支持的音频编码: {0}")]
    UnsupportedAudioCodec(String),

    #[error("RTSP 连接失败: {0}")]
    RtspConnect(String),

    #[error("认证或授权失败: {0}")]
    AuthFailed(String),

    #[error("RTSP 会话失败: {0}")]
    RtspSession(String),

    #[error("SDP 不存在或不受支持: {0}")]
    SdpUnsupported(String),

    #[error("UDP/TCP Transport 协商失败: {0}")]
    TransportNegotiationFailed(String),

    #[error("RTSP 已连接但无媒体数据")]
    PlayNoMedia(u64),

    #[error("RTSP Session 超时: {0}")]
    RtspTimeout(String),

    #[error("生产管线构建失败: {0}")]
    PipelineBuild(String),

    #[error("生产管线运行失败: {0}")]
    PipelineRuntime(String),

    #[error("HLS 输出失败: {0}")]
    HlsOutput(String),
}

impl std::fmt::Debug for ProductionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn string(
            f: &mut std::fmt::Formatter<'_>,
            name: &'static str,
            value: &str,
        ) -> std::fmt::Result {
            f.debug_tuple(name)
                .field(&diagnostics::redact_diagnostic_text(value))
                .finish()
        }
        match self {
            Self::InvalidConfig(value) => string(f, "InvalidConfig", value),
            Self::MulticastJoin(value) => string(f, "MulticastJoin", value),
            Self::UdpBind(value) => string(f, "UdpBind", value),
            Self::ReceiveTimeout(value) => f.debug_tuple("ReceiveTimeout").field(value).finish(),
            Self::RtpStructureInvalid(value) => {
                f.debug_tuple("RtpStructureInvalid").field(value).finish()
            }
            Self::TsStructureInvalid(value) => {
                f.debug_tuple("TsStructureInvalid").field(value).finish()
            }
            Self::MissingStreams => f.write_str("MissingStreams"),
            Self::UnsupportedContainer(value) => string(f, "UnsupportedContainer", value),
            Self::UnsupportedVideoCodec(value) => string(f, "UnsupportedVideoCodec", value),
            Self::UnsupportedAudioCodec(value) => string(f, "UnsupportedAudioCodec", value),
            Self::RtspConnect(value) => string(f, "RtspConnect", value),
            Self::AuthFailed(value) => string(f, "AuthFailed", value),
            Self::RtspSession(value) => string(f, "RtspSession", value),
            Self::SdpUnsupported(value) => string(f, "SdpUnsupported", value),
            Self::TransportNegotiationFailed(value) => {
                string(f, "TransportNegotiationFailed", value)
            }
            Self::PlayNoMedia(value) => f.debug_tuple("PlayNoMedia").field(value).finish(),
            Self::RtspTimeout(value) => string(f, "RtspTimeout", value),
            Self::PipelineBuild(value) => string(f, "PipelineBuild", value),
            Self::PipelineRuntime(value) => string(f, "PipelineRuntime", value),
            Self::HlsOutput(value) => string(f, "HlsOutput", value),
        }
    }
}

impl ProductionError {
    /// 对错误文本中的 rtsp:// URL 做脱敏（保留各变体类型不变）。
    pub fn redacted(self) -> Self {
        fn r(m: &str) -> String {
            redact_diagnostic_text(m)
        }
        match self {
            ProductionError::InvalidConfig(m) => ProductionError::InvalidConfig(r(&m)),
            ProductionError::MulticastJoin(m) => ProductionError::MulticastJoin(r(&m)),
            ProductionError::UdpBind(m) => ProductionError::UdpBind(r(&m)),
            ProductionError::UnsupportedContainer(m) => {
                ProductionError::UnsupportedContainer(r(&m))
            }
            ProductionError::UnsupportedVideoCodec(m) => {
                ProductionError::UnsupportedVideoCodec(r(&m))
            }
            ProductionError::UnsupportedAudioCodec(m) => {
                ProductionError::UnsupportedAudioCodec(r(&m))
            }
            ProductionError::RtspConnect(m) => ProductionError::RtspConnect(r(&m)),
            ProductionError::AuthFailed(m) => ProductionError::AuthFailed(r(&m)),
            ProductionError::RtspSession(m) => ProductionError::RtspSession(r(&m)),
            ProductionError::SdpUnsupported(m) => ProductionError::SdpUnsupported(r(&m)),
            ProductionError::TransportNegotiationFailed(m) => {
                ProductionError::TransportNegotiationFailed(r(&m))
            }
            ProductionError::RtspTimeout(m) => ProductionError::RtspTimeout(r(&m)),
            ProductionError::PipelineBuild(m) => ProductionError::PipelineBuild(r(&m)),
            ProductionError::PipelineRuntime(m) => ProductionError::PipelineRuntime(r(&m)),
            ProductionError::HlsOutput(m) => ProductionError::HlsOutput(r(&m)),
            // 非文本变体原样返回
            other => other,
        }
    }
}

impl From<gstreamer::glib::Error> for ProductionError {
    fn from(e: gstreamer::glib::Error) -> Self {
        diagnostics::diag_error!("GStreamer 运行错误: {e}");
        ProductionError::PipelineRuntime("媒体流错误".into())
    }
}

impl From<gstreamer::glib::BoolError> for ProductionError {
    fn from(e: gstreamer::glib::BoolError) -> Self {
        diagnostics::diag_error!("GStreamer 调用失败: {e}");
        ProductionError::PipelineBuild("内部错误".into())
    }
}

impl From<gstreamer::PadLinkError> for ProductionError {
    fn from(e: gstreamer::PadLinkError) -> Self {
        diagnostics::diag_error!("媒体管线 pad 链接失败: {e}");
        ProductionError::PipelineBuild("内部错误".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_preserves_variant_and_masks_url() {
        let e = ProductionError::RtspConnect(
            "could not connect to rtsp://admin:pw@cam:554/x?tok=1".into(),
        );
        let r = e.redacted();
        match r {
            ProductionError::RtspConnect(m) => {
                assert!(!m.contains("admin:pw") && !m.contains("tok=1"));
                assert!(m.contains("rtsp://cam:554/x"));
            }
            other => panic!("变体类型改变: {other:?}"),
        }
    }

    #[test]
    fn debug_redacts_sensitive_payload() {
        let error = ProductionError::RtspConnect(
            "rtsp://admin:pw@cam:554/live?token=secret http://example.test/private".into(),
        );
        let debug = format!("{error:?}");
        for secret in ["admin", "pw", "token=secret", "example.test"] {
            assert!(!debug.contains(secret), "Debug 泄漏 {secret}: {debug}");
        }
        assert!(debug.contains("rtsp://cam:554/live"));
        assert!(debug.contains("<url>"));
    }

    #[test]
    fn redacted_keeps_non_text_variants() {
        let e = ProductionError::MissingStreams;
        assert_eq!(e.clone().redacted(), e);
    }
}
